<img src="assets/icon.svg" width="64" height="64" alt="">

# Nerve

A self-hosted Discord-style chat for one friend group: text channels, DMs, voice,
and 1080p60 screen sharing with sound. One small Rust server, one native desktop app.

## Layout

| Path | What it is |
|---|---|
| `crates/proto` | Types shared by server and app: every API body and live event |
| `crates/server` | `nerve-server`: HTTP API + live events + voice relay (str0m), SQLite storage |
| `crates/app` | `nerve`: the desktop app (GPUI + gpui-component) |
| `crates/voice` | Microphone, speakers, push-to-talk and the voice connection (libwebrtc) |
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

**Open the same port number twice in firewalls and routers: TCP for the app, UDP for voice.**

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
reconnect with a banner while offline, and voice channels.

A pretend friend for trying it alone (signs in, types, sends three messages):

```sh
cargo run --release -p nerve-app --example friend -- http://127.0.0.1:7878 <username> <password>
```

## Voice

Click a voice channel to join. The panel above your name mutes, deafens and leaves;
**Audio** opens the settings: send by voice (with a level slider) or push-to-talk, echo
cancellation, noise suppression and automatic volume. Click someone in the channel to
change how loud you hear them. The system's default microphone and speakers are used.

Push-to-talk works while a game is in front on Windows and on Linux with X11. macOS asks
for the Accessibility permission first. On Wayland it works while Nerve is in front, and
may work in XWayland games.

Trying voice alone: the parrot joins and repeats what it hears two seconds later. Use
headphones, and only one parrot at a time.

```sh
cargo run --release -p nerve-app --example parrot -- http://127.0.0.1:7878 polly password1 <invite code>
```

Measured on an Apple Silicon Mac, everything on one machine:

| | |
|---|---|
| Clicking a channel → voice connected | about 0.3 s |
| Microphone → other person's speakers, without sound cards and internet | 50–85 ms |
| Server, 30 people in one channel, 3 talking | 17 % of one CPU core, 62 MB |
| Server, 10 people, 3 talking | 4 % of one CPU core, 37 MB |
| Network per person talking | at most 64 kbit/s up, plus packet overhead |

Repeat the server numbers with a throwaway server and
`cargo run --release -p nerve-app --example crowd -- http://127.0.0.1:7900 <owner invite> 30 3 20`.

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
| `GET /gateway` | WebSocket: `identify`, then `ready` + live events; voice signaling |

Wire types live in [`crates/proto`](crates/proto/src/lib.rs).

## Downloads (GitHub builds)

GitHub builds the app (`nerve`) and the server (`nerve-server`) for Windows (x64),
Linux (x64) and macOS (Apple Silicon). Start a build from **Actions → CI → Run workflow**,
by adding the label **build** to a pull request, or by pushing a tag like `v0.1.0`.
The files appear at the bottom of the finished run under **Artifacts**. Each build also
starts the app once on that system and saves a screenshot (`smoke-screenshot-…`).

Every pull request gets the cheaper checks only (format, lints, tests on Linux), because
the repository is private and Actions minutes are limited (macOS minutes count 10×).

The builds aren't signed yet, so the first start shows a warning:
- **Windows:** "Windows protected your PC" → **More info** → **Run anyway**.
- **macOS:** unpack, then in Terminal `xattr -d com.apple.quarantine nerve && ./nerve`.
- **Linux:** unpack, then `./nerve`. Needs a Vulkan driver (standard on desktop distros).

## Check it

```sh
cargo test                                  # all tests
cargo clippy --all-targets -- -D warnings   # lints

# load check: start a fresh server, then with the owner invite from its log:
cargo run --release -p nerve-server --example load -- http://127.0.0.1:8080 <invite> 30 5000
```
