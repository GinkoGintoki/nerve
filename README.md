<img src="assets/icon.svg" width="64" height="64" alt="">

# Nerve

A self-hosted Discord-style chat for one friend group: text channels, DMs, voice,
and 1080p60 screen sharing with sound. One small Rust server, one native desktop app.

## Layout

| Path | What it is |
|---|---|
| `crates/proto` | Types shared by server and app: every API body and live event |
| `crates/server` | `nerve-server`: HTTP API + live events + (later) voice/video relay, SQLite storage |
| `crates/app` | Desktop client built with GPUI *(not started yet)* |

## Run the server

```sh
cargo run --release -p nerve-server -- --listen 0.0.0.0:8080 --data-dir ./data
```

Everything the server stores lives in `--data-dir` (`nerve.db` plus uploads), so backing
up that folder backs up the whole server. Logging is controlled by `NERVE_LOG`
(e.g. `NERVE_LOG=debug`).

## Check it

```sh
cargo test                                  # all tests
cargo clippy --all-targets -- -D warnings   # lints
```
