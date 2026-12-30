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
| `crates/update` | Signed releases, and how the app replaces itself with a new one |
| `crates/setup` | Installing the app on Windows, and removing it |
| `crates/voice` | Microphone, speakers, push-to-talk and the voice connection (libwebrtc) |
| `crates/denoise` | Strong noise suppression: DeepFilterNet 3 with its model (MIT licence, by Hendrik Schröter) |
| `crates/media-spike` | Test app that proved 1080p60 screen share + system sound |

## Run the server

```sh
cargo run --release -p nerve-server -- --listen 0.0.0.0:8080 --data-dir ./data
```

On first start, while no accounts exist, the log prints a single-use **owner invite code**.
Sign up with it first; that account becomes the owner and can create invites for friends.

Everything the server stores lives in `--data-dir` (`nerve.db`, `identity.pem` and the folder `pictures`), so
backing up that folder backs up the whole server. Keep the backup private. Logging is controlled by `NERVE_LOG`
(e.g. `NERVE_LOG=debug`).

Pictures in messages get at most 5 GB (`--pictures-gb`); once that's full, nobody can send more until
messages with pictures are deleted. While somebody shares their screen, all pictures together take at
most 16 Mbit/s of the server's connection (`--picture-mbit`), otherwise as much as there is.

To hand out new versions of the app, see [Releases and updates](#releases-and-updates).

**Open the same port number twice in firewalls and routers: TCP for the app, UDP for voice.**

### Encryption

Everything between the app and the server is encrypted, without a domain name and without
anything to set up. Voice and streams have WebRTC's own encryption.

- At its first start, the server makes a certificate for itself, `identity.pem`. Its fingerprint
  is the server's **identity**, like `abcd-efgh-ijkl-mnop-qrst-uvwx`. The log shows it at every start.
- **Invites end with the identity**, so a friend's app knows the right server from the start. If
  another one answers, it gets nothing: no password, no invite.
- **Signing in on a new computer** without an invite, the app shows the identity and asks. It's the
  right one if your invites end in the same letters.
- If `identity.pem` gets lost, the server gets a new identity, and everyone's app warns and asks.
- Plain HTTP only works on the server's own computer. Elsewhere an app from before encryption is
  told that it needs a newer version, so **update the server and the apps together**. After
  that, everyone signs in once more.

With a domain name, a web server such as Caddy can stand in front of Nerve, on the same computer,
with a certificate from an authority. Apps then accept it without asking, also with an invite
that you created at another address, such as the one at home. (Up to 0.2.5 such an invite was
refused there; the part before its first dash alone worked.) Voice doesn't go through it: open
Nerve's own port for UDP, at the same address.

### Your own characters for new people

Whoever hasn't chosen a picture gets one of the app's animals. To have your own set instead, put
pictures (PNG, JPEG or WebP, any size: the middle is used) into the folder `characters` inside
the server's data directory, and restart the server. They're handed out in the order of the files' names:
`01.png` to the first account, `02.png` to the second, and so on, then from the start again.

## Install the app

On Windows, start the downloaded `nerve-windows-x64.exe`. It asks whether to install itself: then it
has a folder of its own (`%LOCALAPPDATA%\Programs\Nerve`), shortcuts on the desktop and in the Start
menu, and an entry in Windows' list of apps, where it can be removed. That needs no administrator, and
the downloaded file can go. After "Just open it" it runs from where it is and doesn't ask again;
**Install on this computer** is above your name then. Your version is there as well.

Either way it keeps itself up to date (see [Releases and updates](#releases-and-updates)). The sign-in
and settings lie in `%APPDATA%\Nerve`. They stay when Nerve is removed, unless you tick
**Also forget my sign-in and settings**.

## Run the app

```sh
cargo run --release -p nerve-app
```

Enter the server address (e.g. `127.0.0.1:7878`), then either sign in or pick
**Join with invite** and paste the whole invite code. The app remembers the sign-in
(macOS: `~/Library/Application Support/Nerve/session.json`). To run a second,
separately signed-in copy on the same computer, give it its own folder:
`NERVE_CONFIG_DIR=/tmp/nerve-2 cargo run --release -p nerve-app`.

If something goes wrong, `nerve.log` in the same folder tells what happened (Windows:
`%APPDATA%\Nerve`, Linux: `~/.config/nerve`); `nerve-previous.log` is from the run before.
Nothing in it is sent anywhere.

What works so far: sign in / join with invite / sign out, text channels, live messages,
history that loads as you scroll up, "… is typing", who's online, deleting your messages,
admins create text and voice channels (the **+** beside **Text** and **Voice**), rename and delete
them (right click) and make one-time invite codes (copied to the clipboard), automatic
reconnect with a banner while offline, and voice channels.

A pretend friend for trying it alone (signs in, types, sends three messages):

```sh
cargo run --release -p nerve-app --example friend -- http://127.0.0.1:7878 <username> <password>
```

## Pictures and GIFs

A message can have up to ten: **paste** them (screenshots, or files copied in Explorer), **drop** them
anywhere on the window, or click the button with the picture next to the message field. They wait
over the field until you send them. PNG, JPEG, WebP, GIF and BMP work; animations up to 10 MB.

A click shows a picture large; the arrow keys go to the message's other ones. From there it can be
saved or copied (also with Ctrl+C) for other programs.

- Your app makes pictures ready before they're sent: what a camera adds, such as where the photo
  was taken, is left out, and more than 8 megapixels are made smaller. Screenshots stay exact unless
  that takes more than 1.5 MB, as with games; those become JPEGs. A photo with 12 megapixels is
  ready after 0.4 s.
- The chat only fetches small copies (800 pixels), the whole picture comes when you click it.
- GIFs move only while you see them: not in the background, scrolled away or behind something.
  Ten small ones take about 3 % of a processor core (GitHub's computer; without what the graphics
  card does). Each is unpacked once if that takes no more than 8 MB; a larger one takes about 9 %.
- Nerve takes 38 MB of memory in an empty channel, about 120 MB with ten GIFs in sight, and about 135 MB
  after scrolling past 50 pictures.
- While you share your screen, your pictures go out slowly (4 Mbit/s), so that the stream stays smooth.
- Deleting a message deletes its pictures. Whoever isn't a member can't open them.
- Apps up to 0.2.4 show the names of the pictures instead.

A GIF copied in a web browser is pasted as a still picture, because that's all the browser copies.
Save it and drop the file instead.

## Voice

Click a voice channel to join: everyone in it appears over the messages. The round buttons
there are microphone, headphones, screen sharing, audio settings and leaving. The settings:
send by voice (with a level slider) or push-to-talk, echo cancellation, noise suppression
and automatic volume. Click someone to change how loud you hear them. The system's default microphone and speakers are used.

Noise suppression is **Off**, **Standard** (removes steady noise, such as a fan) or **Strong**, the
default: a small neural network, [DeepFilterNet 3](https://github.com/Rikorose/DeepFilterNet),
on your own computer, that leaves only voices. It removes keyboards and mice, takes about a tenth
of one processor core while you talk, and delays your voice by 30 ms. For music or singing choose
another one. If the computer is too busy for it, Nerve says so and goes on with Standard.

Like on Discord, short sounds tell what happens: muting, deafening, joining and leaving, streams that
start or stop, the push-to-talk key, and new messages you don't see. The bell above the
messages switches the last one off, **Audio** all the others. They are Nerve's own, computed while the app
runs; `cargo run -p nerve-voice --example sounds -- <folder>` saves them as files to listen to.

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

## Screen sharing (in progress)

In a voice channel, the button with the screen picks a screen or window (on macOS the system's
own picker), a quality, and whether the computer's sound goes along. Everyone else in the channel
gets a line "… is sharing" with a **Watch** button over the microphone; the **Live** mark below the
sharer's name does the same. The text channel stays next to the stream if the window is at least
1000 pixels wide and it isn't hidden (the button with the speech bubble, which gets a dot when
someone writes); volume and **Stop watching** are at the bottom, next to the microphone.
Only people watching receive the picture and its sound, and while nobody does, nothing is
encoded or sent at all.

While you share, a small picture above **Stop sharing** shows what the others see; clicking it, or
your own **Live** mark, makes it large. It comes straight from your screen: nothing is sent for
it, and nobody sees you as a viewer. It takes five pictures a second, one while you're in another program
or share a whole screen, and none while Nerve is minimized. That costs less than 1 % of one processor core
while you're in another program, about 3 % in Nerve (measured at 1440p).

| Quality | Up to, per viewer | |
|---|---|---|
| 1440p 60 fps | 10 Mbit/s | needs a graphics card that encodes |
| 1440p 30 fps | 7 Mbit/s | |
| 1080p 60 fps | 6 Mbit/s | chosen at first |
| 720p 30 fps | 2.5 Mbit/s | |

Smaller screens and windows are sent as they are, never enlarged.

Every graphics card of the last ten years can do the hard part, encoding the picture, and Nerve
uses it on Windows (NVIDIA, AMD, Intel) and macOS. If there is none, or it fails, the processor
takes over, even in the middle of a stream. While you share, the line next to **Stop sharing** says
what goes out and what makes it, "1440p · 60 fps · graphics card", after an eye with the number of
viewers (point at it for their names). Without any it says "Nobody is watching".

Trying it alone: a stand-in streamer joins the voice channel and shares a moving 1080p60 test
picture with stereo sound (a low tone left, a high tone right, taking turns):

```sh
cargo run --release -p nerve-app --example streamer -- http://127.0.0.1:7878 stella password1 <invite code>
```

Measured with the real app engine and server on one Mac (tests in `crates/app/tests/voice.rs`,
640×360 at 30 fps):

| | |
|---|---|
| Pictures per second reaching the viewer | 30 of 30 |
| Capture → shown on the viewer's screen | median 7 ms, 95% under 18 ms |
| Clicking Live → first picture | 87–370 ms |
| Starting to watch long after the stream began → first picture | 39–106 ms |
| Stream sound | stereo kept: left and right arrive separately |

What a stream costs, on one of GitHub's Linux computers with 4 cores and no graphics card (two apps
and the server together, 1080p at 60 fps, `stream_check -- 1080p60 slide`):

| | Processor | Network, there and back |
|---|---|---|
| Only talking | 5% of a core | 25 kbit/s |
| Sharing, nobody watches | 9% of a core | 26 kbit/s |
| Sharing, one viewer | 55% of a core | 5.2 Mbit/s |

The first viewer sees the first picture after 110 to 250 ms, and from then on all of them.

`cargo run --release -p nerve-voice --example capture_check` lists what can be shared and
captures the first screen for 3 s (Windows and Linux; CI runs it).

On Windows, `cargo run --release -p nerve-capture --example encoder_check` tries every graphics
card encoder in all four qualities and says how fast, how late and how big the pictures come out.

## API (v1, so far)

All under `/api`. Send `Authorization: Bearer <token>` except where marked public.

| | |
|---|---|
| `GET /health`, `GET /info` | public: liveness, server name/version |
| `POST /auth/register` · `POST /auth/login` · `POST /auth/logout` | accounts (register needs an invite) |
| `GET /invites/{code}` | public: invite preview |
| `GET/POST /invites` · `DELETE /invites/{code}` | admins: manage invites |
| `GET /users` · `GET/PATCH /users/me` · `PATCH /users/{id}` | members; owner changes roles |
| `PUT/DELETE /users/me/avatar` · `GET /users/{id}/avatar/{name}` | your own picture (PNG or JPEG, 256×256, at most 300 KB); `User.avatar` has the name, `avatar_given` says that it's from the server's own set |
| `GET/POST /channels` · `PATCH/DELETE /channels/{id}` | list; admins manage |
| `GET/POST /channels/{id}/messages` | history (`before`/`after`/`limit`) and send |
| `PATCH/DELETE /messages/{id}` | author edits; author or admin deletes |
| `POST /pictures?name=` · `PUT /pictures/{id}/small` | a picture for the next message (at most 10 MB), and a small copy of it (at most 1 MB); after an hour without a message it's gone |
| `GET /pictures/{id}` · `GET /pictures/{id}/small` · `DELETE /pictures/{id}` | members; only what isn't sent yet can be deleted by itself |
| `GET /updates/latest` · `GET /updates/{version}/{platform}` | members: the newest app, signed |
| `GET /gateway` | WebSocket: `identify`, then `ready` + live events; voice signaling |

Wire types live in [`crates/proto`](crates/proto/src/lib.rs).

## Releases and updates

**Making a release:** on GitHub, **Actions → Release → Run workflow**. Leave the version empty
for the next one, or type one like `0.3.0`. GitHub runs all checks, builds the app (`nerve`) and
the server (`nerve-server`) for Windows (x64), starts the app once, and signs the result. Tick
**Linux and macOS, too** to build for Linux (x64) and macOS (Apple Silicon) as well. If anything
fails, there is no release. The files are then under **Releases**.

**How it gets to everyone:** the Nerve server hands out new versions, so apps only talk to their
own server and never get one that doesn't fit it.

1. The server looks for a new release every 10 minutes. (A private repository needs a
   [fine-grained token](https://github.com/settings/personal-access-tokens/new) with the
   permission **Contents: Read-only** in `NERVE_GITHUB_TOKEN`. A server without internet: copy
   `update.json` and the `nerve-….gz` files of a release into the folder `updates` in the data
   directory. To look nowhere, set `NERVE_GITHUB_REPO` to nothing.)
2. Running apps download the new version in the background and show **Nerve 0.3.0 is ready ·
   Restart** above your name. Whoever doesn't click gets it with the next start.

The first version that can do this has to be installed by hand, once. So does the server, always:
when a release needs a newer server, the server says so in its log and hands out nothing until
then. All downloads together take at most 16 Mbit/s of the server's connection (`--update-mbit`).

An app accepts only what was signed with the key that GitHub keeps as the secret
`NERVE_UPDATE_KEY`, whoever sends it, and tries whether it starts before replacing itself. If that
key is lost, everyone has to install the next version by hand, so keep a copy in a safe place.
A tag like `v0.3.0-test.1` makes a test release that no server hands out.

## Builds for trying out

Start a build from **Actions → CI → Run workflow** or by adding the label **build** to a pull
request. Both build for Windows only; when started by hand, tick **Linux and macOS, too** for the
others. The files appear at the bottom of the finished run under **Artifacts**. Each build also
starts the app once on that system and saves a screenshot (`smoke-screenshot-…`). These builds
don't update themselves.

Every pull request gets the quicker checks only (format, lints, tests on Linux), because
full builds take long.

The builds aren't signed yet, so the first start shows a warning:
- **Windows:** "Windows protected your PC" → **More info** → **Run anyway**.
- **macOS:** unpack, then in Terminal `xattr -d com.apple.quarantine nerve && ./nerve`.
- **Linux:** unpack, then `./nerve`. Needs a Vulkan driver (standard on desktop distros).

## Check it

```sh
cargo test                                  # all tests
cargo clippy --all-targets -- -D warnings   # lints
.github/check-next-version.sh                # how a release picks its version

# load check: start a fresh server, then with the owner invite from its log:
cargo run --release -p nerve-server --example load -- http://127.0.0.1:8080 <invite> 30 5000
```
