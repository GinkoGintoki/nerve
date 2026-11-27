# media-spike

Throwaway test app answering one question before we build the real client:
**can a native GPUI app with libwebrtc do 1080p60 screen sharing smoothly, and at what cost?**

This version loops back inside one process: capture → encode → WebRTC over localhost UDP →
decode → paint in a GPUI window, with a live stats overlay. Network effects (loss, jitter,
real bandwidth) come in the next step, between two machines.

```sh
cargo run --release -p media-spike -- --source pattern --seconds 20   # synthetic, no permissions needed
cargo run --release -p media-spike -- --source screen                 # your real screen (macOS asks for Screen Recording permission)
cargo run --release -p media-spike -- --help                          # codec, encoder, bitrate, fps options
```

With `--seconds N` it quits after N seconds and prints a summary.

## Results so far (MacBook Pro M1 Pro, macOS 26, 2026-11-27)

Game-like test pattern (detailed scene panning 6 px/frame, moving box, noise patch), 8 Mbps cap:

| Codec / encoder | Sent | fps | Bitrate | Capture→decoded delay | CPU | Memory |
|---|---|---|---|---|---|---|
| H.264, VideoToolbox (hardware) | 1920×1080 | 60 | 5.2 Mbps | p50 8 ms visible, ~20 ms hidden | ~26% of one core* | ~147 MB |
| VP9, libvpx (software) | 1920×1080 | 60 | 7.0 Mbps | p50 8 ms | ~170% | — |
| H.264, OpenH264 (software) | 640×360 | 15 | 6.8 Mbps | p50 222 ms | ~35% | — |

\* includes generating the test pattern itself.

## Findings that the real app must handle

- **macOS needs `-ObjC` at link time** (see `build.rs`), or libwebrtc crashes on start.
- **Start the bandwidth estimate high** (`start = max`, floor ~4 Mbps). Starting low made the
  encoder drop to 540p and never scale back up.
- **Zero playout delay** (`PeerConnectionFactory::with_zero_playout_delay`). With default
  playout smoothing, delay grew to 250 ms+ on loopback. Re-check on real networks.
- **Free GPU images only after they've been replaced on screen**; frames that were never
  painted are just dropped. Holding them leaked ~110 MB/s while the window was hidden.
- **macOS App Nap** slows a hidden app (encode time 6.5 → 16 ms). The real app must opt out,
  because people stream while a game covers the window.
- **Software H.264 can't do 1080p60**; software VP9 can, at ~1.7 cores. Machines without a
  hardware encoder (likely Linux) should send VP9.

## Not tested yet

- Real screen capture (needs Screen Recording permission granted by the person at the machine).
- System audio capture and playback.
- Two machines over a real network, and Windows / Linux.
