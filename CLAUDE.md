# Nerve: notes for agents

Self-hosted Discord alternative for ~30 friends (Kazakhstan, Russia, Europe; Windows/macOS/Linux).
The owner does not read code. They verify behavior, so every feature needs automated tests plus
measurable results (RAM, fps, bitrate, latency) and a short hands-on checklist in the report.

## Decisions (2026-11-27)
- One Cargo workspace. `nerve-proto` holds every wire type; server and app both depend on it.
- Server: single binary, axum + tokio, SQLite via rusqlite (bundled, WAL). Migrations are
  append-only files in `crates/server/migrations`, tracked with `PRAGMA user_version`.
  Voice/video relay (SFU) will live in-process, built on str0m, with watch-on-click and simulcast.
  Media must fall back to TCP/443 (some friends are in Russia).
- Client: native Rust app on GPUI (Zed's UI framework), media via libwebrtc bindings (as Zed does).
  First a test app must prove 1080p60 screen share + system audio; if it fails, fall back to
  Electron + SolidJS. No browser client planned.
- Must-have: every user can stream 1080p60 with system audio; push-to-talk and voice activation.
- Server runs on the owner's home machine: home upload bandwidth is the main constraint.

## Media findings so far (see crates/media-spike/README.md)
- macOS builds that link libwebrtc need `-C link-arg=-ObjC` (crate build.rs).
- Start WebRTC's bandwidth estimate at the max bitrate; use zero playout delay for streams.
- Opt out of macOS App Nap while streaming. Prefer HW H.264; fall back to VP9 (not OpenH264).
- System sound on macOS: ScreenCaptureKit with excludesCurrentProcessAudio (no echo loops);
  Opus stereo via SDP fmtp `stereo=1;maxaveragebitrate`; no AEC/NS on screen sound.

## App (crates/app)
- `gpui-component` is pinned to 0.5.1, the last version built on crates.io `gpui` 0.2.2 (newer
  ones use a `gpui-pre` fork). gpui needs the `runtime_shaders` feature (no full Xcode here).
- Networking (`client.rs`) and chat state (`state.rs`) are UI-free and tested against a real
  in-process server (`tests/client.rs`). UI code calls Tokio through `ui::on_tokio`.
- Cargo.lock pins `libc` 0.2.189 and `mio` 1.2.4: gpui 0.2.2 pulls `xattr` 0.2.3 (via
  gpui_http_client → zed-async-tar), which doesn't compile on Linux with libc ≥ 0.2.190
  (ENOATTR removed). Don't `cargo update` those two until gpui moves on; CI catches it.
- The app logs warnings/errors to stderr (env_logger; `RUST_LOG=info` for more). GPUI reports GPU
  and windowing trouble only through this log.
- Linux smoke test under Xvfb (CI): GPUI's X11 frame loop starts only after an X event wakes it (no
  window manager there), and the Composite extension makes its window screenshot black. CI runs
  Xvfb with `-extension Composite` and nudges the mouse with xdotool. Reproduce locally in Docker
  (rust:1.92.0-bookworm plus the CI apt packages) instead of spending Actions minutes.
- reqwest has no TLS yet (plain http to the home server); add rustls with the deployment work.
- To screenshot only the app window: get its window id with CGWindowListCopyWindowInfo
  (a 10-line Swift tool) and `screencapture -l<id>`. Never capture the whole screen.

## Conventions
- `cargo fmt`, `cargo clippy --all-targets -- -D warnings` and `cargo test` must pass.
- `unsafe` is forbidden workspace-wide (crates that need FFI opt out explicitly).
- API errors are JSON `nerve_proto::ApiError` with a stable `code`.
- SQL lives in `crates/server/src/store.rs`. Any `INSERT/UPDATE ... RETURNING` must go through
  `write_returning`, never `query_row`: a statement reset before completion skips SQLite's
  automatic WAL checkpoint and the WAL grows without bound (regression test in store.rs).
- Every state change publishes a `ServerEvent` through `Hub`, after the DB write succeeds.
