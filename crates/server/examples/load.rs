//! Load check against a running nerve-server.
//!
//! Signs up the owner with the bootstrap invite, creates `users` accounts, connects
//! every account to the gateway, then sends `messages` chat messages from random
//! accounts and measures how long each takes to reach *every* connected client.
//!
//! ```sh
//! cargo run --release -p nerve-server --example load -- http://127.0.0.1:8080 <owner-invite> 30 1000
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use nerve_proto::{AuthResponse, ClientEvent, ServerEvent};
use serde_json::json;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, base, invite, users, messages] = args.as_slice() else {
        eprintln!("usage: load <base-url> <owner-invite> <users> <messages>");
        std::process::exit(2);
    };
    let users: usize = users.parse().unwrap();
    let messages: usize = messages.parse().unwrap();
    let http = reqwest::Client::new();

    let register = |invite: String, name: String| {
        let http = http.clone();
        let url = format!("{base}/api/auth/register");
        async move {
            let res = http
                .post(url)
                .json(&json!({"invite": invite, "username": name, "password": "password123"}))
                .send()
                .await
                .unwrap();
            assert!(
                res.status().is_success(),
                "register failed: {}",
                res.status()
            );
            res.json::<AuthResponse>().await.unwrap()
        }
    };

    let owner = register(invite.clone(), "owner".into()).await;
    let code: serde_json::Value = http
        .post(format!("{base}/api/invites"))
        .bearer_auth(&owner.token)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let code = code["code"].as_str().unwrap().to_owned();
    let mut accounts = vec![owner];
    for i in 1..users {
        accounts.push(register(code.clone(), format!("friend{i}")).await);
    }
    let channels: serde_json::Value = http
        .get(format!("{base}/api/channels"))
        .bearer_auth(&accounts[0].token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let general = channels[0]["id"].as_i64().unwrap();

    // nonce -> (sent at, deliveries so far)
    let pending: Arc<Mutex<HashMap<String, (Instant, usize)>>> = Arc::default();
    let latencies: Arc<Mutex<Vec<Duration>>> = Arc::default();
    let ws_url = format!("{}/api/gateway", base.replacen("http", "ws", 1));
    let mut readers = Vec::new();
    for account in &accounts {
        let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
        let identify = ClientEvent::Identify {
            token: account.token.clone(),
        };
        ws.send(Message::Text(
            serde_json::to_string(&identify).unwrap().into(),
        ))
        .await
        .unwrap();
        let (pending, latencies) = (pending.clone(), latencies.clone());
        readers.push(tokio::spawn(async move {
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(text) = msg else { continue };
                let Ok(ServerEvent::MessageCreated {
                    nonce: Some(nonce), ..
                }) = serde_json::from_str(&text)
                else {
                    continue;
                };
                let mut pending = pending.lock().await;
                let entry = pending.get_mut(&nonce).unwrap();
                entry.1 += 1;
                if entry.1 == users {
                    latencies.lock().await.push(entry.0.elapsed());
                    pending.remove(&nonce);
                }
            }
        }));
    }
    tokio::time::sleep(Duration::from_millis(300)).await; // let everyone identify
    println!("{users} accounts connected; sending {messages} messages");

    let started = Instant::now();
    for i in 0..messages {
        let account = &accounts[i % users];
        let nonce = format!("n{i}");
        pending
            .lock()
            .await
            .insert(nonce.clone(), (Instant::now(), 0));
        let res = http
            .post(format!("{base}/api/channels/{general}/messages"))
            .bearer_auth(&account.token)
            .json(&json!({"content": format!("load message {i} ✨ привет"), "nonce": nonce}))
            .send()
            .await
            .unwrap();
        assert!(res.status().is_success(), "send failed: {}", res.status());
    }
    let elapsed = started.elapsed();
    while !pending.lock().await.is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let mut lat = latencies.lock().await.clone();
    lat.sort();
    let pct = |p: f64| lat[((lat.len() as f64 * p) as usize).min(lat.len() - 1)];
    println!(
        "sent {messages} messages in {:.2}s ({:.0}/s), each delivered to all {users} clients",
        elapsed.as_secs_f64(),
        messages as f64 / elapsed.as_secs_f64()
    );
    println!(
        "send -> received by everyone: p50 {:.1} ms, p99 {:.1} ms, max {:.1} ms",
        pct(0.50).as_secs_f64() * 1e3,
        pct(0.99).as_secs_f64() * 1e3,
        lat.last().unwrap().as_secs_f64() * 1e3
    );
    for reader in readers {
        reader.abort();
    }
}
