//! A pretend friend for trying the app alone: signs in, comes online, types
//! in the first text channel and sends a few messages, then stays online
//! for a while.
//!
//! ```sh
//! cargo run --release -p nerve-app --example friend -- http://127.0.0.1:7878 bob password1
//! ```

use std::time::Duration;

use nerve_app::client::{Api, Gateway, GatewayUpdate, new_nonce};
use nerve_proto::{ClientEvent, ServerEvent};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, server, username, password, ..] = args.as_slice() else {
        anyhow::bail!("usage: friend <server> <username> <password> [stay-online-seconds]");
    };
    let stay = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(30u64);

    let auth = Api::new(server)?.login(username, password).await?;
    let api = Api::new(server)?.with_token(auth.token.clone());
    let (gateway, mut updates) = Gateway::spawn(
        &tokio::runtime::Handle::current(),
        api.gateway_url(),
        auth.token,
    );
    let channel = loop {
        match updates.recv().await {
            Some(GatewayUpdate::Event(event)) => {
                if let ServerEvent::Ready { channels, .. } = *event {
                    break channels
                        .iter()
                        .find(|c| c.kind == nerve_proto::ChannelKind::Text)
                        .map(|c| c.id)
                        .ok_or_else(|| anyhow::anyhow!("no text channel"))?;
                }
            }
            Some(GatewayUpdate::Unauthorized) | None => anyhow::bail!("couldn't connect"),
            Some(_) => {}
        }
    };
    println!("{username} is online");

    let lines = [
        "hi! I'm a pretend friend",
        "this message came from another program, live",
        "you should have seen \"is typing…\" before each one",
    ];
    for line in lines {
        gateway.send(ClientEvent::Typing {
            channel_id: channel,
        });
        tokio::time::sleep(Duration::from_secs(3)).await;
        api.send_message(channel, line, &new_nonce()).await?;
        println!("sent: {line}");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    println!("staying online for {stay} s");
    tokio::time::sleep(Duration::from_secs(stay)).await;
    Ok(())
}
