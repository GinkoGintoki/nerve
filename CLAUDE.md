# Nerve: notes for agents

Self-hosted Discord alternative for a group of ~30 people (Windows/macOS/Linux).
The owner verifies behavior, not code, so every feature needs automated tests plus
measurable results (RAM, fps, bitrate, latency) and a short hands-on checklist in the report.

## Decisions (2026-11-27)
- One Cargo workspace. `nerve-proto` holds every wire type; server and app both depend on it.
- Server: single binary, axum + tokio, SQLite via rusqlite (bundled, WAL). Migrations are
  append-only files in `crates/server/migrations`, tracked with `PRAGMA user_version`.
  Voice/video relay (SFU) will live in-process, built on str0m, with watch-on-click and simulcast.
  Media must fall back to TCP/443 (some networks block UDP).
- Client: native Rust app on GPUI (Zed's UI framework), media via libwebrtc bindings (as Zed does).
  First a test app must prove 1080p60 screen share + system audio; if it fails, fall back to
  Electron + SolidJS. No browser client planned.
- Must-have: every user can stream 1080p60 with system audio; push-to-talk and voice activation.
- The server is meant to run on a home connection: upload bandwidth is the main constraint.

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
- Look: "Twilight" (chosen by the owner 2026-12-26). One landscape for every channel: nothing may
  depend on a channel's name. Everything about a watched stream is at the bottom, next to the
  microphone. Animals are handed out by user id (`ui/art.rs`), until someone chooses a picture.
  Texts are English for now; Russian comes later, as a switch in the settings.
- `ui/art.rs` draws the SVGs of `assets/` in the size they're shown in and keeps the result;
  `ui/frame.rs` is the window's own title bar (none from the system: the top of each screen moves
  the window); `ui/widgets.rs` has the shared buttons, strips and panels. The font (Nunito, OFL) is
  cut down to Latin and Cyrillic: other letters come from the system's fonts.
- Windows itself moves the window, but only if GPUI doesn't call the press handled. It does when
  anything under the mouse has `track_focus`, as the whole main screen has: up to 0.2.1 the window
  couldn't be moved once signed in. So `moves_window` occludes what's behind it. Every Windows build
  drags a real window with a real mouse (`.github/check-window-moves.ps1`).
- The window's buttons lie on no panel (`frame::buttons`): with the cross on the chat's panel, the
  owner took it for the one that closes the chat. A panel that can be hidden has its own button.
- The icon is `assets/icon.svg`; `crates/app/windows/make-icon.py` makes `nerve.ico` out of it, with
  simpler drawings up to 32 pixels. `crates/app/build.rs` builds it into nerve.exe, along with our
  manifest, which has to take the place of GPUI's. `.github/check-icon.ps1` looks for both.
- Window tests (`ui/chat/tests.rs`, `ui/login.rs`) use GPUI's simulated window (dev-dependency
  feature `test-support`): real layout and clicks, nothing on screen. Its `debug_bounds` never
  forgets elements that went away, and keeps two copies that take turns; use `shown()`. On Windows
  the app's 1180×760 window has 1164×751 inside. Keys only reach the window while something focused
  is drawn: the message field, or `stream_focus` where a stream leaves no room for messages.
- GPUI layout traps: a row of `list()` needs `w_full()`, or it gets as wide as its text wants;
  `truncate()` adds "…" only if something else decides the width (`widgets::shortened` otherwise);
  a row with negative margins inside gets too narrow; gpui-component's `Input::h` is for text with
  several lines only (use `with_size`).
- The app logs to stderr and `nerve.log` in its config folder (`logging.rs`; `RUST_LOG` changes
  how much). GPUI reports GPU and windowing trouble only through this log.
- Linux smoke test under Xvfb (CI): GPUI's X11 frame loop starts only after an X event wakes it (no
  window manager there), and the Composite extension makes its window screenshot black. CI runs
  Xvfb with `-extension Composite` and nudges the mouse with xdotool.
- On Windows, build in a folder with a short path (`CARGO_TARGET_DIR=C:/…/nt`): with a long one,
  webrtc-sys fails with "No such file" for headers (paths over 260 characters). A server for the
  app on the same computer must listen on 0.0.0.0 there, or voice never connects.
- Don't build Nerve in the owner's local Docker: other containers share its small disk, and our
  builds have filled it before. Use GitHub Actions for Linux, or ask first.
- The Linux *server* can be built on Windows without Docker or GitHub:
  `cargo-zigbuild` and `ziglang` (from pip, in a venv) and the target `x86_64-unknown-linux-gnu`,
  then `cargo-zigbuild zigbuild --release -p nerve-server --bin nerve-server --target
  x86_64-unknown-linux-gnu.2.36` (the glibc of Debian 12 and newer). The app can't be built so.
- Avatars: the app takes the middle of any picture (256×256, JPEG, or PNG if see-through), the
  server only checks size and format and keeps it in `nerve.db`. `User.avatar` is its hash, so a
  new picture has a new address. Database version 3: a server from before can't open it.
- A server can have its own set of pictures instead of the animals (`characters.rs`, folder
  `characters` in the data directory, read at the start into a temporary table). Characters that
  belong to someone else (games, anime) never go into this public repository or a release: the
  owner of a server puts them there.
- Pictures in messages: files in the folder `pictures`, what's known about them in `nerve.db`
  (database version 4: a server from before can't open it). First each picture is uploaded, then the
  message names their ids; the server deletes what no message took after an hour, and a trigger notes
  the files of deleted messages for `Pictures::tidy`. The server looks at a file's header only
  (`look`), never at its pixels: the app makes everything ready (`crates/app/src/pictures.rs`).
- Apps up to 0.2.4 would show a message with nothing but pictures as an empty one. So with pictures
  `content` says "[names: update Nerve to see it]", and `text` has the real one (`MessageOnWire`).
  Keep it as long as such apps are around.
- `ui/chat/pictures.rs` keeps files (48 MB), what's drawn for 20 s, animations for 4 s after they were
  last on screen. GPUI never frees a `RenderImage` by itself: everything goes through `outdated` and
  `window.drop_image`. An animation's next picture is only asked for by drawing the one before, so
  nothing runs out of sight. All of them change on one beat, because each change draws the window anew.
- Pictures are made smaller with `fast_image_resize`: the `image` crate took 2 s for a phone's photo
  (now 0.4), and as long as the unpacking for each picture of a GIF. Small animations are unpacked
  once and kept (`KEPT`): ten of 2 MB each took 46 % of a core before, and 3 after (on a computer of
  GitHub's that was twice as fast).
- GPUI draws an element with `drag_over` in another way only if it has a hitbox, such as from
  `on_drop`, and doesn't draw anew when dragged files leave the window (`render_drop_here`).
- `check-pictures.ps1` (every Windows build) fills a channel with 50 pictures and 10 GIFs, measures the real
  app, and copies and pastes with Windows' own programs. GitHub has no graphics card: Windows then draws
  the window with threads of its own, which take 2 to 3 cores as soon as anything moves. Ours have
  names, theirs don't. Look at cycles: times per thread miss whatever works for less than a tick.
  `cargo run -p nerve-app --features gallery --bin gallery` fills a channel for looking at.
- The server talks to GitHub with `ureq`, which stays at 3.5 while Cargo.lock has rustls 0.23.46.
- To screenshot only the app window: get its window id with CGWindowListCopyWindowInfo
  (a 10-line Swift tool; take the biggest window, GPUI has helpers) and `screencapture -l<id>`.
  Never capture the whole screen. macOS doesn't draw hidden windows or a locked screen: the picture
  then shows the window's first moment. A throwaway build with `WindowKind::PopUp`, `focus: false`
  and fake sound devices can be looked at without disturbing the owner. Build it in its own folder
  *and* target folder, without `--example` (that turns on GPUI's `test-support`).
- Watching 1440p60 costs the app 34% of one core and 95 MB on an M1 Pro, drawn at 60 fps.

## Releases and updates (crates/update, server `updates.rs`, app `updater.rs`)
- The version comes from the release, not from Cargo.toml: `release.yml` sets `NERVE_VERSION` while
  building. Without it (`nerve_update::RELEASE` is `None`) an app never replaces itself.
- `crates/update/public-key.txt` belongs to the GitHub secret `NERVE_UPDATE_KEY`. Never change it:
  apps out there would refuse every later release.
- Breaking the wire format? Raise `PROTOCOL_VERSION`: a server hands out only apps that speak its
  own. Leave `/api/updates/…` and `SignedRelease` as they are, so that older apps can still update.
- The new version is asked `--version` before it takes over: it must answer that without a window,
  a config folder or a network, or no app will ever update to it.
- Running programs can be renamed on every system, not overwritten; the old file goes away 20 s
  after the next start. Up to 0.2.7 that took a new version away, too, while it was being put in
  place: at 16 Mbit/s the download was done just then. So a server's `--update-mbit` stays at 8 as
  long as there may be such apps.
- GPUI's own `restart` isn't used: on macOS it opens a plain program in Terminal. The new process
  waits for the end of its standard input, which the old one holds.
- Nerve is one file that runs from where it is; the owner doesn't want it to install itself. 0.2.7
  could (on Windows), so `nerve.exe --uninstall` still removes such a one: `uninstall.rs`, checked
  by `.github/check-removal.ps1`. Never run that script on a computer that somebody uses.
- The Release button only shows up on GitHub once `release.yml` is on `main`.

## Encryption (crates/tls, server `tls.rs`, app `client.rs`)
- No domain, no authority: the server makes its own certificate (`identity.pem` in the data folder)
  and apps recognize it by `Identity`, 120 bits of its SHA-256. Invites carry it after the code
  (`code-abcd-…`); the server ignores that part. Never make a new certificate for a damaged one.
- With an identity the app accepts that certificate and nothing else. Without one it accepts what a
  browser would, or fails with `Refused::Unknown` *before* anything is sent; only a person may
  answer that (`LoginView::trust`). Never retry with the identity that was just seen.
- One exception, `Api::join`: an invite made at home carries Nerve's identity, but at a domain name
  the web server in front answers. If an authority vouches for that name, it's fine, and the app
  goes on without an identity. Not for IP addresses, and not for a remembered identity.
- One port for both: the first byte tells TLS from HTTP. Plain HTTP is for this computer only
  (tests, examples, a web server in front). `normalize_server` makes everything else `https://`,
  also what older versions saved. To test encryption on one computer, write `https://127.0.0.1:…`.
- rustls has two providers built in here (aws-lc-rs and ring, through GPUI). Always pass
  `nerve_tls::provider()`: `ClientConfig::builder()` and the like panic.
- The tests in `crates/app/tests/encryption.rs` listen in on a connection, and try impostors.

## Voice (crates/voice, crates/server/src/voice)
- Server: str0m in RTP mode, ICE-lite, one UDP socket on the HTTP port number. Opus packets are
  forwarded as they are. The *client* makes all offers and names who it wants to hear on each
  audio section (`VoiceTrack`); use the same scheme for watch-on-click video.
- Clients ignore the answer's ICE candidate and use the host they reach the gateway at.
- Listening on 0.0.0.0, the relay opens one UDP socket per local address (`sockets.rs`, rescanned
  every 5 s). WebRTC ignores replies from another address than it sent to, and a wildcard socket
  lets the OS pick by route: the app on the server's computer, at 127.0.0.1, sends from its LAN
  address and voice never connected. Setting the source per packet (quinn-udp) doesn't work on macOS.
- Packet numbering belongs to the outgoing section and must survive while nobody is on it:
  restarting it makes the client drop packets as SRTP replays (`Rewrite` in relay.rs).
- libwebrtc traps: `OfferOptions` must have `offer_to_receive_audio: None` (the default turns
  recvonly sections off), and a PeerConnection must be closed before its transceivers drop
  (crash when quitting mid-call; `impl Drop for Connection`).
- Echo/noise/gain filters run in our own APM (`processing.rs`), so the gate sees clean sound.
- Strong noise suppression (`crates/denoise`) is DeepFilterNet 3, a neural network, in pure Rust
  (`tract`). The order matters: echo, network, gain. The gain (AGC2) lifts whatever is left while
  nobody talks, so without the network key clicks come out as loud as speech (-20 dB, microphone
  open 93% of the time; with it -52 dB, 7%). RNNoise was tried too: -22 dB, 75%.
  - Its shortcuts are ours, not upstream's: leaving out only the fine part above 20 dB ruins the
    voice (0.917 instead of 0.990 alike), and the decoders may only be left out after a second
    without a voice, because they have a memory.
  - It takes 0.3 ms per 10 ms of sound while nobody talks, 0.7-1.2 while somebody does; 17 MB of
    memory; 270 ms to load, on a thread of its own while the standard one stands in. Muted: nothing.
  - The microphone's thread has a higher priority (`screen::hurry`): with every core busy it fell
    behind by 3.7 s, now a frame takes 5 ms at most. If it still takes half of the time, the call
    goes on with the standard one, and the user is told.
  - Two things made it deaf for quiet microphones (up to 0.2.4: below about -50 dB nothing at all
    came through). It needs a voice as loud as in its training, so its *features* are made louder
    (`LOUD`), not the sound. And it was trained with a few seconds at a time: from minute to
    minute it gets less sure of a voice, so it starts afresh in a pause (`AFRESH`). Doing that in every
    short pause cost 5% of the voice and let keys through.
  - `nerve.log` says after a call in how much of the sound it heard a voice, and how loud the
    microphone was. A loud microphone and no voice: it's the network. A quiet one: the microphone.
  - It takes made-up voices for noise. Test with `crates/denoise/testdata/speech.raw`.
  - `cargo run --release -p nerve-denoise --example clean -- IN OUT` cleans a recording.
- Echo cancellation has to learn first: until the others have talked for ~5 s it cuts out 30-70% of
  what someone says over them, with headphones too (measured with a computer reading Russian aloud;
  without it 2-4%). So the APM outlives a call (`LEARNED`): whoever comes back loses 3-10%. It's
  still new after the app starts. Teaching it beforehand with made-up sound made both speech and
  echo worse. With loudspeakers, echo gets through for ~3 s after coming back if the sound cards'
  delay changed by 10 ms or more.
- A bad voice? The listener's `nerve.log` says "voice of N: x % missing" if it got lost on the way;
  if there's no such line, it was already bad when it was sent.
- Voice tests (`crates/app/tests/voice.rs`) use the real engine with fake devices. Never use a
  non-empty push-to-talk key in tests: it opens macOS's Accessibility question.
- Linux builds need clang >= 21 (`.github/install-linux-packages.sh`); Windows needs the static C
  runtime (`.cargo/config.toml`).

- The app's own sounds (`crates/voice/src/sounds.rs`, rules in `crates/app/src/sounds.rs`) are
  computed, in Discord's manner but not its recordings (copyright). In a call they must go through
  the call's mixer: only then echo cancellation removes them from the microphone. Without a call,
  `Player` opens the speakers for as long as something plays (sound starts after 20-30 ms). Window
  tests replace `play_alone`, so they are silent.

## Screen sharing (same connection as voice; `crates/voice/src/stream.rs`)
- Every media section has a `TrackKind` (Voice, Screen, ScreenSound). The offer names the client's
  sending sections (`sending`) and, per receiving section, whose voice or stream it wants
  (`tracks`). Watching is opt-in: only watchers get video. `VoiceState.stream` says who shares.
- One video format end to end: H.264 constrained baseline (profile `42e0`, any level; macOS lists
  `42e034` for receiving), packetization mode 1. The server asks the streamer for a full picture
  (PLI) when someone starts watching and when a viewer asks, at most every 300 ms.
- Like on Discord, a stream is only sent while somebody watches. The server tells whoever shares who
  watches (`VoiceViewers`, only to that connection, on change); servers up to 0.2.0 never say, so
  "watched" is what the app assumes. `Outlet` (stream.rs) is what capture and sound look at; a
  capturer that isn't wanted still looks once a second whether its window exists. The first picture
  always goes as far as the encoder: it opens our own one, and stops libwebrtc's black pictures
  (`NativeVideoSource` makes them up until it gets one).
- The switch is `active` of the video section's encoding (`send_if_watched`, `start_sending`). Going
  from inactive to active resets the encoder. Three things made streams start jerkily without a
  graphics card (and CI's stream test flaky); all were measured by logging what WebRTC tells its
  encoder (`SetRates`, in a patched webrtc-sys). OpenH264 pays for pictures that were too big by
  skipping the next ones ("iContinualSkipFrames is large" on stderr), or they wait in line:
  - Encoding before the estimate was raised: the first pictures got 30 kbit/s, up to 2 s of nothing.
  - WebRTC tells the encoder to expect the average of the last 3 s in pictures a second. After a
    while without a viewer that's 1, and pictures came out up to 10 times too big. So the picture a
    stream starts with is handed over many times first (`copies` in stream.rs); WebRTC counts them
    all and encodes the last one.
  - The first full picture goes out in a burst, WebRTC takes that for congestion, and for 0.1 s
    falls to 0.85x of what was sent until then: voice. Hence the lower limit during a stream's first
    second (`START` in room.rs); half of what the stream needs isn't enough.
- WebRTC's timestamps for sound stand still while it's given none (those for pictures go on). The
  relay puts the pause back in (`Rewrite::map`). Otherwise the listener's jitter buffer takes the next
  packet for a very late one, and from then on plays the sound up to a second after the picture.
- The server's answer names H.264 level 5.2 (`H264_PROFILE` in relay.rs). Encoders plan for that
  level: with 3.1, VideoToolbox was told to expect 13 fps at 1080p and 7 at 1440p.
- 1440p60 is too much for OpenH264 (37 fps with `film` on an M1 Pro, 60 when little moves), so
  there's 1440p30 too (28.5 fps). VideoToolbox does 1440p60 at 60 fps, 43 ms delay (1080p: 21).
- WebRTC's bandwidth estimate falls to ~0.85x of what was just sent on any overuse signal: with only
  voice going out that's 50-90 kbps, and it then grows only 8%/s while a stream uses all it gets
  (the owner's second share: 6 fps for 12 s, 30 s to recover; same on loopback). So every share
  starts the estimate high (`set_bitrate` with a start does work at any time), and `room.rs` raises
  the max bitrate whenever the stream gets too little, which makes WebRTC probe. Starting low and
  only probing isn't enough: the encoder needs seconds to get over an oversized first picture.
- The relay stamps packets when they *arrive* (`Datagram.at`), not when it handles them: the
  streamer's WebRTC takes a queue in our server for a congested network.
- Opus decoders take their channel count from our *own* description: receiving sections need
  `stereo=1` or a stereo stream plays as mono (`stereo_receiving`).
- Dev builds optimize all dependencies (`[profile.dev.package."*"]`): unoptimized str0m crypto is
  too slow for media tests. Screen tests take the `MACHINE` lock exclusively.
- Linux: libwebrtc's screen capture calls GIO (the desktop portal over D-Bus) but doesn't link it;
  `crates/voice/build.rs` links gio/gobject/glib. Only programs that use capture fail without it,
  and `cargo clippy` never links: run `cargo test --no-run` (CI's "Build tests") to catch it.
- CI's Linux machine has ~9 GB free disk after the toolchain; test programs each carry all of
  WebRTC, so CI builds them with line-table debug info only (with full debug info, the first PR #15
  run lost its runner, most likely to a full disk).
- Linux hardware H.264: webrtc-sys compiles in VAAPI (Intel/AMD) when libva's headers exist at
  build time, and NVENC when `$CUDA_HOME/include/cuda.h` does; both are loaded at run time, so the
  app still starts without them. Without either, Linux encodes with OpenH264.
- OpenH264 in WebRTC's screen mode (`is_screencast`) takes big movement for a new page: it sends a
  full picture and skips the next ones (detailed movement at 720p30: 4 fps, 67 of 68 pictures full;
  the "burst of full pictures" of PR #15). So software-encoded streams are marked as video and may
  not be scaled (`MaintainFramerateAndResolution`; Balanced goes to 540p at 20 fps). Hardware
  encoders keep screen mode: as video, VideoToolbox sent nothing for seconds. What's left: scene
  detection still sends ~2 full pictures a second in extreme 720p30 movement, each a 60-130 ms
  hitch, and still text looks worse than from VideoToolbox (27 vs 39 dB). WebRTC has no setting for
  either; our own encoder (part 3) should end both.
- `NERVE_VIDEO_ENCODER=software` makes a Mac share like Windows does. Run the voice tests both ways.
- Measure streams with `cargo run --release -p nerve-app --example stream_check -- 720p30 film 10`:
  frames per second, spacing, delay. `film` is the hard case; stripes hide encoder trouble.
  Screen tests on < 4 cores only check that the stream works (`expected_fps` = 10).
- WebRTC logs reach `log` under target `libwebrtc`, info as Debug: `RUST_LOG=libwebrtc=debug`.
  It reports a BUNDLE payload-type collision (Opus 111 with voice vs stereo settings); harmless
  so far, but give the stereo Opus its own payload type if a libwebrtc update rejects it.
- The macOS libwebrtc build has no FFmpeg H.264 decoder (VideoToolbox decodes); Linux CI decodes
  fine, and the owner watched a Mac's 1080p60 stream on Windows.
- Windows: this libwebrtc build has only software video encoders there. `nerve_capture::encoder`
  drives the graphics card through Media Foundation, and `crates/voice/src/encoder.rs` hands the
  finished pictures to WebRTC (`NativeVideoSource::new_encoded`, backend `PreEncoded`) and passes
  back its wishes (full picture, bitrate). If there's no such encoder, or it breaks mid-stream,
  `Connection::switch_outgoing` gives the section a raw source again: new track *and* encoder
  backend, never `Auto` (WebRTC then keeps the pass-through and drops everything).
- NVIDIA's encoder (owner's RTX 5070 Ti, driver 616.64) takes a buffer of ~4 s unless told
  otherwise (`AVEncCommonBufferSize`, in *bytes*, fixed once open): 23 Mbit/s instead of 10 for
  seconds at 1440p60. With 250 ms it keeps within a few percent and full pictures stay big enough;
  Windows' own encoder goes to the worst quality (QP 51) with such a buffer, so it keeps its own.
  It can't go below ~5.4 Mbit/s at 1440p60 with `film`. WebRTC never drops pre-encoded pictures,
  so `Budget` (voice/encoder.rs) leaves some out *before* encoding when too much comes out.
- WebRTC hands over its wishes only while it's given a finished picture. So never hold pictures
  back for long: right after a full one it wants 30 kbit/s for a moment, and `Budget` once waited
  7 s for that to cover the full picture, deaf to viewers who came meanwhile (now 0.5 s at most).
- `NERVE_VIDEO_ENCODER=windows` takes Windows' own encoder (processor) through that whole path:
  that's how CI, which has no graphics card, can run it. It does *not* cover the event-driven part
  of `encoder/windows.rs`, which only graphics cards use. Tests on all systems use a pretended card
  that plays `crates/app/tests/clip.h264` (`Share.encoders`).
- WebRTC's Windows Graphics Capture ("modern way") is only found on a thread that has joined COM;
  otherwise it falls back to GDI without a word. Whether ours had was down to luck (the encoder's
  search joins, a second share in the same call doesn't search). Hence `screen::prepare_thread`
  before each `DesktopCapturer`, also for the list. A 2560x1392 window on the owner's PC: 4 ms a
  picture instead of 20; next to a game with every core busy 60 a second instead of 28-33. Raising
  the *graphics* priority (`D3DKMTSetProcessSchedulingPriorityClass`) changed nothing; the thread's
  did. The modern way repeats a closed window's last picture for ever, and reports a "permanent"
  error when the first picture is late: `Health` (voice/desktop.rs) deals with both.
- Whole screens go the modern way only if nerve.exe's manifest names Windows 10 (`supportedOS`).
  Otherwise Windows says it's Windows 8, WebRTC believes it, and takes DXGI or GDI: those leave
  out the mouse pointer (nobody saw it up to 0.2.4). Our manifest does; examples that capture get it
  from `crates/voice/build.rs`. `check-window-capture.ps1` looks for a real pointer in both.
- Your own stream (`Mirror`, stream.rs) is a wish for one picture at a time, renewed each time the
  last one was drawn. So nothing is captured for a minimized window. `FrameSink::wanted` tells
  apart pictures for viewers, for yourself and for nobody; only the first kind reaches the encoder.
  Small: 5 a second, 1 while Nerve is in the background or a whole screen is shared (it may show
  itself). One costs 1.7 ms at 1440p plus the capture, full size 4.1.
- `nerve.log` says which way is used, and "capture is slow: ..." when fewer than 90% of the pictures
  are taken. Few pictures *sent* without that line: look for `Budget`'s "were left out".
- `mfplat.dll` is loaded by hand: European "N" editions of Windows lack it, and the app wouldn't
  start there if it were linked (CI looks for it in nerve.exe).
- The line next to "Stop sharing" shows what goes out and what encodes it (`Update::ShareSending`),
  the one before a watched stream's volume what arrives (`Update::ScreenArriving`).
  Ask the owner for that line, and for `nerve.log` (next to `session.json`; `logging.rs`).

## Computer sound (crates/capture: all system interfaces that WebRTC's capturer lacks)
- Rule: with a screen, viewers hear everything the sharer hears, with a window only its program
  (`Whose`). Never Nerve itself, or they'd hear themselves. If sound fails, the picture is still
  shared and `StreamInfo.sound` is corrected (`ShareSilent`); never take everyone's sound instead.
- Windows: WASAPI process loopback excluding our process *tree*, so a browser started by clicking a
  link in Nerve would be silent too. Needs Windows 10 2004. For a window it includes the tree of the
  window's process instead (`program.rs`). If Nerve is in that tree (opened from the browser's list
  of downloads, say) there's no sound, and the sharer is told why.
- Windows' "process tree" is only the process and what it started *itself* (measured on Server 2022
  and 2025). Programs with Windows' built-in Edge play their sound one generation further down, so
  `together.rs` looks twice a second for such processes and mixes them in.
- Linux: an unconnected PipeWire stream, linked by hand to every `Stream/Output/Audio` node that
  isn't ours and has no `node.link-group` (effects pass on other programs' sound). The `pipewire`
  crate needs headers newer than Ubuntu 22.04's, hence ubuntu-24.04 in CI (glibc 2.39).
- macOS: one ScreenCaptureKit stream gives picture and sound (`mac.rs`), already scaled to 1080p;
  the system picker spares the "screen recording" permission. A window comes with its program's
  sound only. A still screen delivers no pictures, so the last one is repeated for new viewers.
- Sound that stops must be filled with silence (`Blocks`): gaps make viewers' jitter buffers grow.
- `check-program-sound.ps1` (every Windows build, on a pretended sound card) has a "game" with a
  window and a "browser" play at the same time, and measures the delay: 57-74 ms for both ways.
- `sound_check` plays a tone itself and records another process's. CI runs it on every push on Linux
  (`.github/check-linux-sound.sh`, pretended speaker) and, with the `build` label, on Windows
  (virtual sound card, in a job of its own) and macOS.
- macOS counts everything started by the same parent ("responsible process") as our own sound:
  with Nerve started from a terminal, whatever else that terminal's program plays is left out.
  Started from Finder, only Nerve is. CI's check starts its other program with `launchctl submit`.
- To type-check nerve-capture for Windows on a Mac:
  `cargo clippy -p nerve-capture --all-targets --target x86_64-pc-windows-msvc`.
- Sound arrives ~40 ms after its picture (`picture_and_sound_arrive_together`), without the sound
  cards' and capture's own delay.

## Conventions
- `cargo fmt`, `cargo clippy --all-targets -- -D warnings` and `cargo test` must pass.
- Builds are for Windows only for now (owner's wish, 2026-12-28), also with the label `build`; the
  tests still run on Linux. Nothing compiles the macOS code meanwhile: before a release for it, or
  after changing `mac.rs`, start CI by hand with "Linux and macOS, too".
- `unsafe` is forbidden workspace-wide (crates that need FFI opt out explicitly).
- API errors are JSON `nerve_proto::ApiError` with a stable `code`.
- SQL lives in `crates/server/src/store.rs`. Any `INSERT/UPDATE ... RETURNING` must go through
  `write_returning`, never `query_row`: a statement reset before completion skips SQLite's
  automatic WAL checkpoint and the WAL grows without bound (regression test in store.rs).
- Every state change publishes a `ServerEvent` through `Hub`, after the DB write succeeds.
