# media-spike

Throwaway test app answering one question before we build the real client:
**can a native GPUI app with libwebrtc do 1080p60 screen sharing with system sound smoothly,
and at what cost?**

This version loops back inside one process: capture → encode → WebRTC over localhost UDP →
decode → paint in a GPUI window, with a live stats overlay. Network effects (loss, jitter,
real bandwidth) come in the next step, between two machines.

```sh
cargo run --release -p media-spike -- --source pattern --seconds 20   # synthetic, no permissions needed
cargo run --release -p media-spike -- --source screen                 # your real screen + system sound (needs Screen & System Audio Recording permission)
cargo run --release -p media-spike -- --source screen --play          # …and play the received sound through the speakers
cargo run --release -p media-spike -- --help                          # codec, encoder, bitrate, fps options
```

With `--seconds N` it quits after N seconds and prints a summary.

Sound (`--audio`): `system` captures everything the Mac plays **except this app** (so its own
playback can never loop back), `tone` sends a 1 kHz beep every 500 ms and measures delay by
detecting each beep on the receiving side, `off` sends none. The default is `system` for the
screen and `tone` for the test pattern. Sound goes as stereo Opus in music mode (128 kbps cap,
no echo cancellation or noise suppression, which would ruin music and games).

## Results so far (MacBook Pro M1 Pro, macOS 26, 2026-11-27)

Game-like test pattern (detailed scene panning 6 px/frame, moving box, noise patch), 8 Mbps cap:

| Codec / encoder | Sent | fps | Bitrate | Capture→decoded delay | CPU | Memory |
|---|---|---|---|---|---|---|
| H.264, VideoToolbox (hardware) | 1920×1080 | 60 | 5.2 Mbps | p50 8 ms visible, ~20 ms hidden | ~26% of one core* | ~147 MB |
| VP9, libvpx (software) | 1920×1080 | 60 | 7.0 Mbps | p50 8 ms | ~170% | — |
| H.264, OpenH264 (software) | 640×360 | 15 | 6.8 Mbps | p50 222 ms | ~35% | — |

\* includes generating the test pattern itself.

Sound with the test tone, alongside the H.264 stream above (2026-11-30, window in background):

| Codec | Bitrate | Beep sent → heard | Glitches | Jitter buffer | Frames/s sent / received | Lost |
|---|---|---|---|---|---|---|
| Opus stereo (music mode) | ~78 kbps* | p50 51 ms, p95 53 ms (34 beeps) | 0.00% | 39 ms | 100 / 100 | 0 |

\* Opus spends less than the 128 kbps cap on a plain tone; music will use more.

Real screen + real system sound (2026-11-30, Retina 3456×2234 display, macOS system sounds
played with `afplay` during the run):

| | Result |
|---|---|
| Video | captured 60 fps at 3456×2234, sent 1668×1080 (aspect kept) at 60 fps, 0.5–0.8 Mbps (mostly static desktop) |
| Video delay | capture → decoded p50 16 ms, p95 16 ms |
| Sound | Opus stereo, 128 kbps, levels identical on both ends (e.g. −9 dB sent / −9 dB heard) |
| Sound delay | sharp sound handed to WebRTC → heard: p50 79 ms, p95 90 ms (7 clicks) |
| Glitches / lost | 0.00% concealed, 0 packets lost |
| CPU / memory | 63–75% of one core, 205–257 MB |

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
- **ScreenCaptureKit system sound needs the Swift compatibility libraries at link time**;
  `build.rs` adds the folder next to the active `swiftc`, so Command Line Tools are enough.
- **Exclude our own process from system sound** (`excludesCurrentProcessAudio`), or friends'
  voices played by the app get sent back to them.
- **Opus needs `stereo=1; maxaveragebitrate` in the SDP**, or WebRTC sends mono voice-quality audio.
- **Audio delay is mostly the receive jitter buffer** (39 of 51 ms on a perfect loopback), so
  sound lands ~33 ms after the picture (51 vs 18 ms). That's below what people notice
  (~100 ms), but worth tuning later.
- **Retina capture is the CPU cost**: converting and scaling 3456×2234 frames on the CPU takes
  the app from ~40% to ~75% of a core. The real app should have ScreenCaptureKit deliver frames
  already scaled to 1080p.
- **System sound sits ~60 ms in the jitter buffer** (vs ~40 ms for the evenly paced tone),
  because ScreenCaptureKit hands over audio in bursts. In one run the buffer briefly grew to
  0.7 s in the first 5 seconds, then recovered. Pacing the feed on a 10 ms clock should fix both.
- **Software H.264 can't do 1080p60**; software VP9 can, at ~1.7 cores. Machines without a
  hardware encoder (likely Linux) should send VP9.

Checked by ear (2026-11-30): `--play` gives the expected double sound, with no howl or echo loop.

## Not tested yet

- Two machines over a real network, and Windows / Linux.
