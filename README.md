<img src="assets/icon.svg" width="64" height="64" alt="">

# Nerve

A self-hosted Discord-style chat for one friend group: text channels, DMs, voice,
and 1080p60 screen sharing with sound. One small Rust server, one native desktop app.

## Layout

| Path | What it is |
|---|---|
| `crates/proto` | Types shared by server and app: every API body and live event |
| `crates/server` | `nerve-server`: HTTP API + live events + (later) voice/video relay, SQLite storage |
| `crates/app` | `nerve`: the desktop app (GPUI + gpui-component) |
| `crates/media-spike` | Test app that proved 1080p60 screen share + system sound |

## Run the server

```sh
cargo run --release -p nerve-server -- --listen 0.0.0.0:8080 --data-dir ./data
```

On first start, while no accounts exist, the log prints a single-use **owner invite code**.
Sign up with it first; that account becomes the owner and can create invites for friends.

Everything the server stores lives in `--data-dir` (`nerve.db` plus uploads), so backing
up that folder backs up the whole server. Logging is controlled by `NERVE_LOG`
(e.g. `NERVE_LOG=debug`).

## Run the app

```sh
cargo run --release -p nerve-app
```

Enter the server address (e.g. `127.0.0.1:7878`), then either sign in or pick
**Join with invite** and use an invite code. The app remembers the sign-in
(macOS: `~/Library/Application Support/Nerve/session.json`). To run a second,
separately signed-in copy on the same computer, give it its own folder:
`NERVE_CONFIG_DIR=/tmp/nerve-2 cargo run --release -p nerve-app`.

What works so far: sign in / join with invite / sign out, text channels, live messages,
history that loads as you scroll up, "… is typing", who's online, deleting your messages,
admins create channels and one-time invite codes (copied to the clipboard), automatic
reconnect with a banner while offline. Voice channels are listed but not working yet.

A pretend friend for trying it alone (signs in, types, sends three messages):

```sh
cargo run --release -p nerve-app --example friend -- http://127.0.0.1:7878 <username> <password>
```

## API (v1, so far)

All under `/api`. Send `Authorization: Bearer <token>` except where marked public.

| | |
|---|---|
| `GET /health`, `GET /info` | public: liveness, server name/version |
| `POST /auth/register` · `POST /auth/login` · `POST /auth/logout` | accounts (register needs an invite) |
| `GET /invites/{code}` | public: invite preview |
| `GET/POST /invites` · `DELETE /invites/{code}` | admins: manage invites |
| `GET /users` · `GET/PATCH /users/me` · `PATCH /users/{id}` | members; owner changes roles |
| `GET/POST /channels` · `PATCH/DELETE /channels/{id}` | list; admins manage |
| `GET/POST /channels/{id}/messages` | history (`before`/`after`/`limit`) and send |
| `PATCH/DELETE /messages/{id}` | author edits; author or admin deletes |
| `GET /gateway` | WebSocket: `identify`, then `ready` + live events |

Wire types live in [`crates/proto`](crates/proto/src/lib.rs).

## Check it

```sh
cargo test                                  # all tests
cargo clippy --all-targets -- -D warnings   # lints

# load check: start a fresh server, then with the owner invite from its log:
cargo run --release -p nerve-server --example load -- http://127.0.0.1:8080 <invite> 30 5000
```
