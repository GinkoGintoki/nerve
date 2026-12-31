//! The WebRTC connection to the server.
//!
//! Sending: one audio section for the microphone and, from the first time a
//! screen is shared, a video section for its picture and an audio section for
//! its sound. Receiving: one audio section per other person in the channel,
//! plus a video and an audio section for the stream being watched.
//!
//! Sections are never removed, only reused: when someone leaves, the next
//! person to join is heard on their section, and sharing again uses the same
//! outgoing sections.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use futures_util::{FutureExt, StreamExt};
use libwebrtc::audio_source::AudioSourceOptions;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::audio_stream::native::NativeAudioStream;
use libwebrtc::native::packet_trailer::{self, PacketTrailerHandler};
use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::prelude::*;
use libwebrtc::rtp_parameters::DegradationPreference;
use libwebrtc::rtp_sender::VideoEncoderBackend;
use libwebrtc::stats::RtcStats;
use libwebrtc::video_codec::VideoCodec;
use libwebrtc::video_source::VideoResolution;
use libwebrtc::video_source::native::NativeVideoSource;
use libwebrtc::video_stream::native::NativeVideoStream;
use nerve_proto::{OutgoingTrack, TrackKind, UserId, VoiceTrack};
use tokio::sync::{mpsc, watch};
use tokio::time::MissedTickBehavior;

use crate::devices::Playback;
use crate::encoder::{self, Encoders, Own};
use crate::room::{self, Room};
use crate::stream::{
    Arriving, FrameSink, Mirror, Outlet, Picture, Quality, Sending, Share, SoundSink, Stage, Way,
    to_picture, wall_clock_us,
};
use crate::{Controls, RATE, Update, VoiceSettings};

/// Discord's default quality. Opus at this rate is close to transparent for
/// one voice.
const VOICE_BITRATE: u64 = 64_000;
/// Stereo Opus at this rate carries music and games well.
const SCREEN_SOUND_BITRATE: u64 = 128_000;
const STATS_EVERY: Duration = Duration::from_secs(2);
/// The H.264 variant the server relays: constrained baseline (profile
/// `42e0`, at any level), which every hardware encoder and decoder supports.
const H264_PROFILE: &str = "42e0";

pub enum Command {
    People(Vec<UserId>),
    Watch(Option<UserId>),
    Share(Option<Share>),
    /// Somebody watches what is shared, or nobody does any more.
    Watched(bool),
    Answer {
        id: u32,
        sdp: String,
        port: u16,
    },
    VolumesChanged,
    /// For tests: believe the network takes only this much.
    PretendNetwork(u64),
}

/// One incoming section.
struct Section {
    transceiver: RtpTransceiver,
    kind: TrackKind,
    /// Its place in the mixer, for sound.
    slot: Option<usize>,
    user: Option<UserId>,
    heard: Heard,
}

/// What has arrived on a voice's section so far, as WebRTC counts it.
#[derive(Default)]
struct Heard {
    /// All that was played, and how much of it had to be made up.
    samples: u64,
    made_up: u64,
    /// Packets. Goes down when a late one still comes.
    lost: i64,
}

impl Heard {
    /// How much is missing of what was played since `before`, in percent.
    fn holes_since(&self, before: &Heard) -> u64 {
        let played = self.samples.saturating_sub(before.samples);
        let made_up = self.made_up.saturating_sub(before.made_up);
        made_up * 100 / played.max(1)
    }
}

/// The sections a shared screen goes out on.
struct Outgoing {
    picture: RtpTransceiver,
    sound: RtpTransceiver,
    /// The server has answered an offer with them.
    known: bool,
    /// Where pictures go in: raw ones, or encoded ones if `finished`.
    frames: NativeVideoSource,
    finished: bool,
    /// Writes into each picture when it was captured.
    trailer: PacketTrailerHandler,
    samples: NativeAudioSource,
}

/// What is needed to carry on when an encoder of ours breaks.
struct Encoding {
    way: Arc<Mutex<Way>>,
    quality: Quality,
    /// Why ours broke, when it did.
    broken: mpsc::UnboundedReceiver<String>,
    on_graphics_card: bool,
}

pub struct Connection {
    host: String,
    pc: PeerConnection,
    factory: PeerConnectionFactory,
    voice: RtpTransceiver,
    microphone: NativeAudioSource,
    outgoing: Option<Outgoing>,
    /// WebRTC's own encoder for screens is the graphics card's.
    hardware: bool,
    encoding: Option<Encoding>,
    /// Somebody watches what is shared. Assumed until the server says
    /// otherwise: older ones never say.
    watched: bool,
    outlet: Outlet,
    mirror: Mirror,
    /// Screen and sound capture while sharing; dropping them stops it.
    sharing: Mutex<Vec<Box<dyn Send>>>,
    watching: Option<UserId>,
    pictures: watch::Sender<Option<Arc<Picture>>>,
    /// Whether pictures that arrive are shown (not after switching off).
    showing: Arc<AtomicBool>,
    states: mpsc::UnboundedReceiver<PeerConnectionState>,
    playback: Arc<Playback>,
    controls: Arc<Controls>,
    updates: mpsc::UnboundedSender<Update>,
    sections: Vec<Section>,
    last_offer: u32,
    /// An offer is waiting for its answer.
    waiting: bool,
    /// Watches over the stream's share of the network, while sharing.
    room: Option<Room>,
    /// Sections changed since the last offer.
    outdated: bool,
    found_server: bool,
}

impl Connection {
    pub fn new(
        host: &str,
        playback: Arc<Playback>,
        controls: Arc<Controls>,
        updates: mpsc::UnboundedSender<Update>,
        pictures: watch::Sender<Option<Arc<Picture>>>,
        mirror: Mirror,
    ) -> anyhow::Result<Self> {
        // Show each picture as soon as it's decoded: for a live stream, low
        // delay beats perfectly even pacing.
        let factory = PeerConnectionFactory::with_zero_playout_delay();
        let hardware = has_hardware_encoder(&factory);
        let pc = factory
            .create_peer_connection(RtcConfiguration::default())
            .map_err(|e| anyhow!("creating the voice connection: {e:?}"))?;
        // Clean-up happens in `processing`, so WebRTC's own stays off.
        let microphone = NativeAudioSource::new(AudioSourceOptions::default(), RATE, 1, 0);
        let track = factory.create_audio_track("voice", microphone.clone());
        let voice = pc
            .add_transceiver(
                MediaStreamTrack::Audio(track),
                RtpTransceiverInit {
                    direction: RtpTransceiverDirection::SendOnly,
                    stream_ids: vec!["voice".into()],
                    send_encodings: vec![RtpEncodingParameters {
                        max_bitrate: Some(VOICE_BITRATE),
                        ..Default::default()
                    }],
                },
            )
            .map_err(|e| anyhow!("adding the microphone: {e:?}"))?;
        only_opus(&factory, &voice)?;

        let (state_tx, states) = mpsc::unbounded_channel();
        pc.on_connection_state_change(Some(Box::new(move |state| {
            let _ = state_tx.send(state);
        })));
        Ok(Self {
            host: host.trim_matches(['[', ']']).to_owned(),
            pc,
            factory,
            voice,
            microphone,
            outgoing: None,
            hardware,
            encoding: None,
            watched: true,
            outlet: Outlet::default(),
            mirror,
            sharing: Mutex::default(),
            watching: None,
            pictures,
            showing: Arc::new(AtomicBool::new(false)),
            states,
            playback,
            controls,
            updates,
            sections: Vec::new(),
            last_offer: 0,
            waiting: false,
            room: None,
            outdated: false,
            found_server: false,
        })
    }

    pub fn microphone(&self) -> NativeAudioSource {
        self.microphone.clone()
    }

    /// Runs until the engine is dropped.
    pub async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        let mut stats = tokio::time::interval(STATS_EVERY);
        let mut room = tokio::time::interval(room::CHECK_EVERY);
        // Not to catch up on all the time without a stream.
        room.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let broken = async {
                match &mut self.encoding {
                    Some(encoding) => encoding.broken.recv().await,
                    None => None,
                }
            };
            let result = tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => self.command(command).await,
                    None => break,
                },
                Some(state) = self.states.recv() => {
                    self.state_changed(state);
                    Ok(())
                }
                Some(why) = broken => self.encoder_broke(&why),
                _ = stats.tick() => {
                    self.report_ping().await;
                    Ok(())
                }
                () = self.outlet.ready() => self.start_sending(),
                _ = room.tick(), if self.room.is_some() => {
                    self.check_room().await;
                    Ok(())
                }
            };
            if let Err(err) = result {
                log::warn!("voice: {err:#}");
                let _ = self.updates.send(Update::Failed(format!("{err:#}")));
                break;
            }
        }
    }

    async fn command(&mut self, command: Command) -> anyhow::Result<()> {
        match command {
            Command::People(people) => {
                if self.assign(&people)? || self.last_offer == 0 {
                    self.outdated = true;
                }
                self.offer_if_needed().await
            }
            Command::Watch(user) => {
                if self.watching != user {
                    self.watching = user;
                    self.watch_sections()?;
                    self.outdated = true;
                }
                self.offer_if_needed().await
            }
            Command::Share(share) => {
                self.stop_sharing();
                if let Some(share) = share {
                    let (webrtc_can, quality) = (self.hardware, share.quality);
                    let own = match share.encoders.clone() {
                        Some(given) => Some(given),
                        // Tries them out, which takes a moment.
                        None => tokio::task::spawn_blocking(move || {
                            encoder::choose(webrtc_can, quality)
                        })
                        .await
                        .unwrap_or(None),
                    };
                    if self.outgoing.is_none() {
                        self.add_outgoing(own.is_some())?;
                        self.outdated = true;
                    }
                    if let Err(err) = self.start_sharing(share, own) {
                        self.stop_sharing();
                        let message = format!("Sharing didn't start: {err:#}");
                        let _ = self.updates.send(Update::Problem(message));
                    }
                }
                self.offer_if_needed().await
            }
            Command::Watched(watched) => {
                self.watched = watched;
                self.send_if_watched()
            }
            Command::Answer { id, sdp, port } if self.waiting && id == self.last_offer => {
                self.waiting = false;
                self.accept(&sdp, port).await?;
                self.send_if_watched()?;
                self.offer_if_needed().await
            }
            Command::Answer { .. } => Ok(()),
            Command::PretendNetwork(bits_per_second) => self
                .pc
                .set_bitrate(BitrateSettings {
                    min_bitrate_bps: None,
                    start_bitrate_bps: Some(bits_per_second),
                    max_bitrate_bps: None,
                })
                .map_err(|e| anyhow!("bitrate: {e:?}")),
            Command::VolumesChanged => {
                let settings = self.controls.settings();
                let mut mixer = self.playback.mixer.lock().unwrap();
                for section in &self.sections {
                    if let (Some(user), Some(slot)) = (section.user, section.slot) {
                        mixer.set_volume(slot, volume(&settings, section.kind, user));
                    }
                }
                Ok(())
            }
        }
    }

    /// Give everyone a voice section. Returns whether anything changed.
    fn assign(&mut self, people: &[UserId]) -> anyhow::Result<bool> {
        let mut changed = false;
        for section in &mut self.sections {
            if section.kind == TrackKind::Voice
                && section.user.is_some_and(|u| !people.contains(&u))
            {
                section.user = None;
                changed = true;
            }
        }
        let settings = self.controls.settings();
        for &user in people {
            let voices = || self.sections.iter().filter(|s| s.kind == TrackKind::Voice);
            if voices().any(|s| s.user == Some(user)) {
                continue;
            }
            let free = self
                .sections
                .iter()
                .position(|s| s.kind == TrackKind::Voice && s.user.is_none());
            let index = match free {
                Some(free) => free,
                None => self.add_section(TrackKind::Voice)?,
            };
            let section = &mut self.sections[index];
            section.user = Some(user);
            if let Some(slot) = section.slot {
                let volume = volume(&settings, TrackKind::Voice, user);
                self.playback.mixer.lock().unwrap().reset_slot(slot, volume);
            }
            changed = true;
        }
        Ok(changed)
    }

    /// Point the stream sections at the person now watched.
    fn watch_sections(&mut self) -> anyhow::Result<()> {
        self.showing
            .store(self.watching.is_some(), Ordering::Relaxed);
        let _ = self.pictures.send(None);
        for kind in [TrackKind::Screen, TrackKind::ScreenSound] {
            let index = match self.sections.iter().position(|s| s.kind == kind) {
                Some(index) => index,
                None => self.add_section(kind)?,
            };
            let section = &mut self.sections[index];
            section.user = self.watching;
            if let Some(slot) = section.slot {
                let volume = self.controls.settings().stream_volume;
                self.playback.mixer.lock().unwrap().reset_slot(slot, volume);
            }
        }
        Ok(())
    }

    fn add_section(&mut self, kind: TrackKind) -> anyhow::Result<usize> {
        let media = match kind {
            TrackKind::Voice | TrackKind::ScreenSound => MediaType::Audio,
            TrackKind::Screen => MediaType::Video,
        };
        let transceiver = self
            .pc
            .add_transceiver_for_media(
                media,
                RtpTransceiverInit {
                    direction: RtpTransceiverDirection::RecvOnly,
                    stream_ids: vec![],
                    send_encodings: vec![],
                },
            )
            .map_err(|e| anyhow!("adding an incoming section: {e:?}"))?;
        let slot = match transceiver.receiver().track() {
            Some(MediaStreamTrack::Audio(track)) => {
                only_opus(&self.factory, &transceiver)?;
                let channels = if kind == TrackKind::ScreenSound { 2 } else { 1 };
                let slot = {
                    let mut mixer = self.playback.mixer.lock().unwrap();
                    if channels == 2 {
                        mixer.add_stereo_slot()
                    } else {
                        mixer.add_slot()
                    }
                };
                let playback = self.playback.clone();
                tokio::spawn(async move {
                    let mut stream = NativeAudioStream::new(track, RATE as i32, channels);
                    while let Some(frame) = stream.next().await {
                        playback.mixer.lock().unwrap().push(slot, &frame.data);
                    }
                });
                Some(slot)
            }
            Some(MediaStreamTrack::Video(track)) => {
                only_h264(&self.factory, &transceiver, false)?;
                // Reads the capture time each frame carries.
                let trailer =
                    packet_trailer::create_receiver_handler(&self.factory, &transceiver.receiver());
                trailer.set_enabled(true);
                track.set_packet_trailer_handler(trailer);
                let stream = NativeVideoStream::new(track);
                tokio::spawn(receive_pictures(
                    stream,
                    self.pictures.clone(),
                    self.showing.clone(),
                ));
                None
            }
            None => anyhow::bail!("an incoming section has no track"),
        };
        self.sections.push(Section {
            transceiver,
            kind,
            slot,
            user: None,
            heard: Heard::default(),
        });
        Ok(self.sections.len() - 1)
    }

    /// Where WebRTC takes the shared pictures from: raw ones, or `finished`
    /// ones that our own encoder made.
    fn picture_source(&self, finished: bool) -> NativeVideoSource {
        // Adapts to the size of the pictures it gets; this is a first guess.
        let size = VideoResolution {
            width: 1920,
            height: 1080,
        };
        if finished {
            return NativeVideoSource::new_encoded(size);
        }
        // The second argument says "this is a screen". The software encoder
        // (OpenH264) then takes every big movement for a new page: it sends
        // a full picture and skips the next ones to make up for it, so games
        // and videos arrive at 4 pictures a second instead of 30. Graphics
        // cards have no such mode, but WebRTC holds back the start of what
        // isn't a screen.
        NativeVideoSource::new(size, self.hardware)
    }

    /// What WebRTC does with the pictures of that source.
    fn encoder_backend(&self, finished: bool) -> VideoEncoderBackend {
        match (finished, self.hardware) {
            (true, _) => VideoEncoderBackend::PreEncoded,
            (false, true) => VideoEncoderBackend::Hardware,
            (false, false) => VideoEncoderBackend::Software,
        }
    }

    /// The sections a screen goes out on; made once, kept while connected.
    fn add_outgoing(&mut self, finished: bool) -> anyhow::Result<()> {
        let quality = Quality::FULL_HD_60;
        let frames = self.picture_source(finished);
        let track = self.factory.create_video_track("screen", frames.clone());
        let picture = self
            .pc
            .add_transceiver(
                MediaStreamTrack::Video(track),
                RtpTransceiverInit {
                    direction: RtpTransceiverDirection::SendOnly,
                    stream_ids: vec!["screen".into()],
                    send_encodings: vec![RtpEncodingParameters {
                        // See `send_if_watched`.
                        active: false,
                        max_bitrate: Some(quality.max_bitrate),
                        max_framerate: Some(quality.fps as f64),
                        ..Default::default()
                    }],
                },
            )
            .map_err(|e| anyhow!("adding the screen: {e:?}"))?;
        only_h264(&self.factory, &picture, true)?;
        let sender = picture.sender();
        // WebRTC picks the graphics card by itself if it can.
        if finished || !self.hardware {
            sender.set_video_encoder_backend(self.encoder_backend(finished));
        }
        // Each frame carries its capture time, for measuring the delay.
        let trailer = packet_trailer::create_sender_handler(&self.factory, &sender);
        trailer.set_enabled(true);
        frames.set_packet_trailer_handler(trailer.clone());

        let samples = NativeAudioSource::new(AudioSourceOptions::default(), RATE, 2, 0);
        let track = self
            .factory
            .create_audio_track("screen-sound", samples.clone());
        let sound = self
            .pc
            .add_transceiver(
                MediaStreamTrack::Audio(track),
                RtpTransceiverInit {
                    direction: RtpTransceiverDirection::SendOnly,
                    stream_ids: vec!["screen".into()],
                    send_encodings: vec![RtpEncodingParameters {
                        max_bitrate: Some(SCREEN_SOUND_BITRATE),
                        ..Default::default()
                    }],
                },
            )
            .map_err(|e| anyhow!("adding the screen's sound: {e:?}"))?;
        only_opus(&self.factory, &sound)?;
        self.outgoing = Some(Outgoing {
            picture,
            sound,
            known: false,
            frames,
            finished,
            trailer,
            samples,
        });
        Ok(())
    }

    /// Have WebRTC send `finished` pictures from now on, or encode raw ones.
    fn switch_outgoing(&mut self, finished: bool) -> anyhow::Result<NativeVideoSource> {
        let outgoing = self.outgoing.as_ref().context("no outgoing sections")?;
        if outgoing.finished == finished {
            return Ok(outgoing.frames.clone());
        }
        let frames = self.picture_source(finished);
        frames.set_packet_trailer_handler(outgoing.trailer.clone());
        let track = self.factory.create_video_track("screen", frames.clone());
        let sender = outgoing.picture.sender();
        sender
            .set_track(Some(MediaStreamTrack::Video(track)))
            .map_err(|e| anyhow!("changing the encoder: {e:?}"))?;
        sender.set_video_encoder_backend(self.encoder_backend(finished));
        if let Some(outgoing) = &mut self.outgoing {
            (outgoing.frames, outgoing.finished) = (frames.clone(), finished);
        }
        Ok(frames)
    }

    /// Our encoder gave up while sharing: WebRTC's takes over.
    fn encoder_broke(&mut self, why: &str) -> anyhow::Result<()> {
        log::warn!("the encoder broke, WebRTC's takes over: {why}");
        let Some(encoding) = &self.encoding else {
            return Ok(());
        };
        let (way, quality) = (encoding.way.clone(), encoding.quality);
        encoder::forget(quality);
        *way.lock().unwrap() = Way::Closed;
        let frames = self.switch_outgoing(false)?;
        self.adapt_to(quality, false)?;
        *way.lock().unwrap() = Way::WebRtc(frames);
        if let Some(encoding) = &mut self.encoding {
            encoding.on_graphics_card = self.hardware;
        }
        Ok(())
    }

    fn start_sharing(
        &mut self,
        share: Share,
        own: Option<Arc<dyn Encoders>>,
    ) -> anyhow::Result<()> {
        let quality = share.quality;
        let finished = own.is_some();
        let frames = self.switch_outgoing(finished)?;
        self.adapt_to(quality, finished)?;

        let (tell_broken, broken) = mpsc::unbounded_channel();
        let on_graphics_card = own.as_ref().map_or(self.hardware, |o| o.on_graphics_card());
        let way = Arc::new(Mutex::new(match own {
            Some(encoders) => Way::Own(Own::new(encoders, frames, quality, tell_broken)),
            None => Way::WebRtc(frames),
        }));
        let (outlet, mirror) = (self.outlet.clone(), self.mirror.clone());
        let sink = FrameSink::new(way.clone(), outlet, mirror, quality, self.updates.clone());
        self.encoding = Some(Encoding {
            way,
            quality,
            broken,
            on_graphics_card,
        });
        self.send_if_watched()?;
        let outgoing = self.outgoing.as_ref().context("no outgoing sections")?;
        let screen = share.screen.start(sink)?;
        let mut sharing = self.sharing.lock().unwrap();
        sharing.push(screen);
        if let Some(sound) = share.sound {
            let samples = SoundSink::new(outgoing.samples.clone(), self.outlet.clone());
            match sound.start(samples) {
                Ok(sound) => sharing.push(sound),
                // Better a silent stream than none.
                Err(err) => {
                    let why = format!("Your screen is shared without sound: {err:#}");
                    log::warn!("{why}");
                    let _ = self.updates.send(Update::ShareSilent(why));
                }
            }
        }
        Ok(())
    }

    /// What WebRTC may assume that the network takes: at least `least`, at
    /// most `most`, and `now` to begin with.
    fn assume(&self, least: Option<u64>, now: Option<u64>, most: u64) -> anyhow::Result<()> {
        self.pc
            .set_bitrate(BitrateSettings {
                min_bitrate_bps: least,
                start_bitrate_bps: now,
                max_bitrate_bps: Some(most),
            })
            .map_err(|e| anyhow!("bitrate: {e:?}"))
    }

    /// Send what is shared once the server knows the section it comes on and
    /// somebody watches; stop when either ends.
    ///
    /// WebRTC mustn't encode anything before that: it gives the first pictures
    /// what it believes the network takes, next to nothing while only voice
    /// goes out. The software encoder then needs seconds to make up for a full
    /// picture that was a hundred times too big. Switched on, it starts anew.
    fn send_if_watched(&mut self) -> anyhow::Result<()> {
        let Some(outgoing) = &self.outgoing else {
            return Ok(());
        };
        let shared = self.encoding.as_ref().map(|e| e.way.clone());
        let wanted = shared.filter(|_| outgoing.known && self.watched);
        if wanted.is_some() == self.outlet.is_wanted() {
            return Ok(());
        }
        log::info!(
            "sending the screen: {}",
            if wanted.is_some() { "on" } else { "off" }
        );
        let Some(way) = wanted else {
            self.outlet.set(Stage::Closed);
            // Measuring the network takes some of it.
            if let Some(room) = self.room.take() {
                self.assume(None, None, room.needs() * 2)?;
            }
            return self.encode(false);
        };
        self.outlet.set(Stage::Opening);
        let ours = matches!(&*way.lock().unwrap(), Way::Own(_));
        // WebRTC's encoder needs a picture first; see `copies`.
        if ours { self.start_sending() } else { Ok(()) }
    }

    /// Whether WebRTC encodes the pictures it's given.
    fn encode(&self, on: bool) -> anyhow::Result<()> {
        let outgoing = self.outgoing.as_ref().context("no outgoing sections")?;
        let sender = outgoing.picture.sender();
        let mut params = sender.parameters();
        for encoding in &mut params.encodings {
            encoding.active = on;
        }
        sender
            .set_parameters(params)
            .map_err(|e| anyhow!("switching the picture: {e:?}"))
    }

    /// Everything is prepared: from now on pictures go out.
    fn start_sending(&mut self) -> anyhow::Result<()> {
        let Some(encoding) = &self.encoding else {
            return Ok(());
        };
        let needs = encoding.quality.max_bitrate + SCREEN_SOUND_BITRATE + VOICE_BITRATE;
        // Take for granted at first that the network takes the whole stream:
        // the encoder needs seconds to get over a first picture that was far
        // too big for a low rate. Then `check_room` keeps an eye on it.
        self.assume(Some(needs), Some(needs), needs * 2)?;
        self.encode(true)?;
        if let Way::Own(own) = &mut *encoding.way.lock().unwrap() {
            own.start_over();
        }
        self.room = Some(Room::new(needs, Instant::now()));
        self.outlet.set(Stage::Open);
        Ok(())
    }

    /// The most that WebRTC may send, and what to give up first when the
    /// network or the encoder can't take it.
    fn adapt_to(&self, quality: Quality, finished: bool) -> anyhow::Result<()> {
        let outgoing = self.outgoing.as_ref().context("no outgoing sections")?;
        let sender = outgoing.picture.sender();
        let mut params = sender.parameters();
        // Left to choose, WebRTC shrinks what the software encoder sends to
        // 540p at 20 fps as soon as a lot moves.
        params.set_degradation_preference(if self.hardware && !finished {
            DegradationPreference::Balanced
        } else {
            DegradationPreference::MaintainFramerateAndResolution
        });
        for encoding in &mut params.encodings {
            encoding.max_bitrate = Some(quality.max_bitrate);
            encoding.max_framerate = Some(quality.fps as f64);
        }
        sender
            .set_parameters(params)
            .map_err(|e| anyhow!("picture quality: {e:?}"))?;
        Ok(())
    }

    fn stop_sharing(&mut self) {
        // Taken out first: the capture threads stop while being dropped.
        let running = std::mem::take(&mut *self.sharing.lock().unwrap());
        drop(running);
        if let Some(encoding) = self.encoding.take() {
            *encoding.way.lock().unwrap() = Way::Closed;
        }
        self.mirror.clear();
        if let Err(err) = self.send_if_watched() {
            log::warn!("{err:#}");
        }
    }

    async fn offer_if_needed(&mut self) -> anyhow::Result<()> {
        if self.waiting || !self.outdated {
            return Ok(());
        }
        let offer = self
            .pc
            .create_offer(OfferOptions {
                ice_restart: false,
                // The default, `Some(false)`, turns receiving sections off.
                offer_to_receive_audio: None,
                offer_to_receive_video: None,
            })
            .await
            .map_err(|e| anyhow!("creating the voice offer: {e:?}"))?;
        let offer =
            SessionDescription::parse(&stereo_receiving(&offer.to_string()), SdpType::Offer)
                .map_err(|e| anyhow!("the voice offer: {e:?}"))?;
        self.pc
            .set_local_description(offer.clone())
            .await
            .map_err(|e| anyhow!("applying the voice offer: {e:?}"))?;
        let tracks = self
            .sections
            .iter()
            .filter_map(|s| {
                Some(VoiceTrack {
                    mid: s.transceiver.mid()?,
                    user_id: s.user?,
                    kind: s.kind,
                })
            })
            .collect();
        let mut sending = vec![(&self.voice, TrackKind::Voice)];
        if let Some(out) = &self.outgoing {
            sending.push((&out.picture, TrackKind::Screen));
            sending.push((&out.sound, TrackKind::ScreenSound));
        }
        let sending = sending
            .into_iter()
            .filter_map(|(transceiver, kind)| {
                Some(OutgoingTrack {
                    mid: transceiver.mid()?,
                    kind,
                })
            })
            .collect();
        self.last_offer += 1;
        self.waiting = true;
        self.outdated = false;
        let _ = self.updates.send(Update::Offer {
            id: self.last_offer,
            sdp: offer.to_string(),
            tracks,
            sending,
        });
        Ok(())
    }

    async fn accept(&mut self, sdp: &str, port: u16) -> anyhow::Result<()> {
        let music = self.outgoing.as_ref().and_then(|o| o.sound.mid());
        let sdp = opus_sdp(&without_candidates(sdp), music.as_deref());
        let answer = SessionDescription::parse(&sdp, SdpType::Answer)
            .map_err(|e| anyhow!("the server's voice answer: {e:?}"))?;
        self.pc
            .set_remote_description(answer)
            .await
            .map_err(|e| anyhow!("applying the voice answer: {e:?}"))?;
        if let Some(outgoing) = &mut self.outgoing {
            // They got a name with the offer. (`current_direction` says it
            // too, but takes the whole app down as long as there's none.)
            outgoing.known = outgoing.picture.mid().is_some();
        }
        if self.found_server {
            return Ok(());
        }
        let mut addresses: Vec<_> = tokio::net::lookup_host((self.host.as_str(), port))
            .await
            .with_context(|| format!("finding {}", self.host))?
            .map(|address| address.ip())
            .collect();
        // WebRTC sends from this computer's network address, and Windows
        // delivers nothing from there to 127.0.0.1. A server here that
        // listens on every address also hears us at the network one.
        if cfg!(windows) && addresses.iter().any(|ip| ip.is_loopback()) {
            addresses.extend(network_address());
        }
        for (n, address) in addresses.iter().enumerate() {
            let line = format!(
                "candidate:{n} 1 udp {} {} {port} typ host",
                2_130_706_431 - n,
                address
            );
            let candidate = IceCandidate::parse("0", 0, &line)
                .map_err(|e| anyhow!("server address {address}: {e:?}"))?;
            self.pc
                .add_ice_candidate(candidate)
                .await
                .map_err(|e| anyhow!("server address {address}: {e:?}"))?;
        }
        self.found_server = true;
        Ok(())
    }

    fn state_changed(&self, state: PeerConnectionState) {
        log::info!("voice connection: {state:?}");
        let update = match state {
            PeerConnectionState::Connected => Update::Connected(true),
            PeerConnectionState::Disconnected => Update::Connected(false),
            PeerConnectionState::Failed => {
                Update::Failed("the voice connection was interrupted".into())
            }
            _ => return,
        };
        let _ = self.updates.send(update);
    }

    /// Have WebRTC measure the network if the stream gets too little of it.
    async fn check_room(&mut self) {
        let Some(room) = &mut self.room else {
            return;
        };
        let result = match room.start_is_over(Instant::now()) {
            true => {
                let needs = room.needs();
                self.assume(None, None, needs * 2)
            }
            false => self.measure_if_needed().await,
        };
        if let Err(err) = result {
            log::warn!("the network's limits: {err:#}");
        }
    }

    async fn measure_if_needed(&mut self) -> anyhow::Result<()> {
        let (Some(room), Ok(stats)) = (&mut self.room, self.pc.get_stats().await) else {
            return Ok(());
        };
        let estimate = stats.iter().find_map(|s| match s {
            RtcStats::CandidatePair(p) if p.candidate_pair.nominated => {
                Some(p.candidate_pair.available_outgoing_bitrate as u64)
            }
            _ => None,
        });
        let Some(limit) = estimate.and_then(|e| room.check(e, Instant::now())) else {
            return Ok(());
        };
        log::debug!("the stream gets {estimate:?} bit/s; measuring up to {limit}");
        // It measures when the limit goes up, so make sure it does.
        self.assume(None, None, limit)?;
        self.assume(None, None, limit + 1)
    }

    /// Write down when a voice arrives with holes: whether what someone calls
    /// a bad voice got lost on the way or was never sent.
    fn note_holes(&mut self, stats: &[RtcStats]) {
        for section in &mut self.sections {
            let (Some(user), TrackKind::Voice) = (section.user, section.kind) else {
                continue;
            };
            let mid = section.transceiver.mid();
            let Some(voice) = stats.iter().find_map(|s| match s {
                RtcStats::InboundRtp(i) if Some(&i.inbound.mid) == mid.as_ref() => Some(i),
                _ => None,
            }) else {
                continue;
            };
            let heard = Heard {
                samples: voice.inbound.total_samples_received,
                // WebRTC also counts what it fills longer silences with.
                made_up: voice
                    .inbound
                    .concealed_samples
                    .saturating_sub(voice.inbound.silent_concealed_samples),
                lost: voice.received.packets_lost,
            };
            let before = std::mem::replace(&mut section.heard, heard);
            let holes = section.heard.holes_since(&before);
            if holes >= 5 {
                log::info!(
                    "voice of {user}: {holes} % missing, {} packets lost, {:.0} ms jitter",
                    section.heard.lost - before.lost,
                    voice.received.jitter * 1000.0,
                );
            }
        }
    }

    async fn report_ping(&mut self) {
        let Ok(stats) = self.pc.get_stats().await else {
            return;
        };
        self.note_holes(&stats);
        let round_trip = stats.iter().find_map(|s| match s {
            RtcStats::CandidatePair(p) if p.candidate_pair.nominated => {
                Some(p.candidate_pair.current_round_trip_time)
            }
            _ => None,
        });
        if let Some(seconds) = round_trip {
            let ms = (seconds * 1000.0).round() as u32;
            let _ = self.updates.send(Update::Ping { ms });
        }
        let watched = self.sections.iter().find(|s| s.kind == TrackKind::Screen);
        let watched = watched.and_then(|s| Some((s.user?, s.transceiver.mid()?)));
        for s in &stats {
            match s {
                RtcStats::OutboundRtp(o) if o.stream.kind == "video" => {
                    if let Some(encoding) = &self.encoding {
                        let _ = self.updates.send(Update::ShareSending(Sending {
                            width: o.outbound.frame_width,
                            height: o.outbound.frame_height,
                            fps: o.outbound.frames_per_second.round() as u32,
                            on_graphics_card: encoding.on_graphics_card,
                        }));
                    }
                    log::info!(
                        "screen sent: {}x{} {:.0} fps, {} frames ({} full), target {:.0} kbps, \
                     limited by {:?}, encoder {}, {} lost-packet and {} full-picture requests",
                        o.outbound.frame_width,
                        o.outbound.frame_height,
                        o.outbound.frames_per_second,
                        o.outbound.frames_encoded,
                        o.outbound.key_frames_encoded,
                        o.outbound.target_bitrate / 1000.0,
                        o.outbound.quality_limitation_reason,
                        o.outbound.encoder_implementation,
                        o.outbound.nack_count,
                        o.outbound.pli_count,
                    )
                }
                RtcStats::InboundRtp(i) if i.stream.kind == "video" => {
                    if let Some((user, mid)) = &watched
                        && *mid == i.inbound.mid
                    {
                        let _ = self.updates.send(Update::ScreenArriving {
                            user: *user,
                            arriving: Arriving {
                                width: i.inbound.frame_width,
                                height: i.inbound.frame_height,
                                fps: i.inbound.frames_per_second.round() as u32,
                            },
                        });
                    }
                    log::info!(
                        "screen received: {}x{} {:.0} fps, {} decoded ({} full), {} dropped, \
                     {} freezes, {} packets lost, {} lost-packet and {} full-picture requests",
                        i.inbound.frame_width,
                        i.inbound.frame_height,
                        i.inbound.frames_per_second,
                        i.inbound.frames_decoded,
                        i.inbound.key_frames_decoded,
                        i.inbound.frames_dropped,
                        i.inbound.freeze_count,
                        i.received.packets_lost,
                        i.inbound.nack_count,
                        i.inbound.pli_count,
                    )
                }
                _ => {}
            }
        }
    }
}

impl Drop for Connection {
    /// Stop capturing, then close, whichever way this ends (hanging up, an
    /// error, or the app quitting mid-call): libwebrtc crashes when a section
    /// outlives a connection that was never closed.
    fn drop(&mut self) {
        self.stop_sharing();
        self.pc.close();
        self.sections.clear();
        self.outgoing = None;
    }
}

/// Decoded pictures to the app, newest only, as B, G, R, A.
async fn receive_pictures(
    mut stream: NativeVideoStream,
    pictures: watch::Sender<Option<Arc<Picture>>>,
    showing: Arc<AtomicBool>,
) {
    while let Some(mut frame) = stream.next().await {
        // Skip ahead if the app fell behind; never queue old pictures.
        while let Some(Some(newer)) = stream.next().now_or_never() {
            frame = newer;
        }
        if !showing.load(Ordering::Relaxed) {
            continue;
        }
        let delay_us = frame
            .frame_metadata
            .as_ref()
            .and_then(|m| m.user_timestamp)
            .map(|sent| wall_clock_us().saturating_sub(sent));
        let picture = to_picture(&*frame.buffer, delay_us);
        let _ = pictures.send(Some(Arc::new(picture)));
    }
}

/// The server relays nothing else, and the offer gets much shorter.
fn only_opus(factory: &PeerConnectionFactory, section: &RtpTransceiver) -> anyhow::Result<()> {
    let opus = factory
        .get_rtp_receiver_capabilities(MediaType::Audio)
        .codecs
        .into_iter()
        .filter(|c| c.mime_type.eq_ignore_ascii_case("audio/opus"))
        .collect();
    section
        .set_codec_preferences(opus)
        .map_err(|e| anyhow!("choosing the Opus codec: {e:?}"))
}

/// Where other computers on the same network find this one.
fn network_address() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // Sends nothing, only picks the way out (the address is a documentation
    // example).
    socket.connect("192.0.2.1:9").ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// Whether the graphics card can encode the shared picture, as WebRTC's own
/// encoders go: on macOS always, on Windows never yet.
fn has_hardware_encoder(factory: &PeerConnectionFactory) -> bool {
    std::env::var("NERVE_VIDEO_ENCODER").as_deref() != Ok("software")
        && factory
            .video_encoder_codecs(VideoEncoderBackend::Hardware)
            .contains(&VideoCodec::H264)
}

/// The one H.264 variant the server relays, plus resending lost packets.
fn only_h264(
    factory: &PeerConnectionFactory,
    section: &RtpTransceiver,
    sending: bool,
) -> anyhow::Result<()> {
    let capabilities = if sending {
        factory.get_rtp_sender_capabilities(MediaType::Video)
    } else {
        factory.get_rtp_receiver_capabilities(MediaType::Video)
    };
    let codecs: Vec<_> = capabilities
        .codecs
        .into_iter()
        .filter(|c| {
            c.mime_type.eq_ignore_ascii_case("video/rtx")
                || (c.mime_type.eq_ignore_ascii_case("video/h264")
                    && is_relayed_h264(c.sdp_fmtp_line.as_deref().unwrap_or("")))
        })
        .collect();
    if !codecs
        .iter()
        .any(|c| c.mime_type.eq_ignore_ascii_case("video/h264"))
    {
        anyhow::bail!("this build of the app can't handle H.264 video");
    }
    section
        .set_codec_preferences(codecs)
        .map_err(|e| anyhow!("choosing the H.264 codec: {e:?}"))
}

/// Constrained baseline in packetization mode 1, whatever the level.
fn is_relayed_h264(format: &str) -> bool {
    let param = |key: &str| {
        format
            .split(';')
            .find_map(|p| p.trim().strip_prefix(key)?.strip_prefix('='))
    };
    param("packetization-mode") == Some("1")
        && param("profile-level-id")
            .is_some_and(|id| id.len() == 6 && id[..4].eq_ignore_ascii_case(H264_PROFILE))
}

fn volume(settings: &VoiceSettings, kind: TrackKind, user: UserId) -> f32 {
    match kind {
        TrackKind::Voice => settings.volumes.get(&user).copied().unwrap_or(1.0),
        TrackKind::Screen | TrackKind::ScreenSound => settings.stream_volume,
    }
}

/// The server's own idea of its address is a placeholder; we know better.
fn without_candidates(sdp: &str) -> String {
    sdp.split_inclusive('\n')
        .filter(|l| !l.starts_with("a=candidate:") && !l.starts_with("a=end-of-candidates"))
        .collect()
}

/// How our Opus encoders should work, set through the answer (what the far
/// side asks for is what gets sent). Voice: error correction for lost
/// packets, (almost) nothing sent during silence, a fixed rate. The shared
/// screen's sound (section `music`): stereo, a higher rate, never silent.
fn opus_sdp(sdp: &str, music: Option<&str>) -> String {
    let voice = format!("minptime=10;useinbandfec=1;usedtx=1;maxaveragebitrate={VOICE_BITRATE}");
    let stereo = format!(
        "stereo=1;sprop-stereo=1;useinbandfec=1;usedtx=0;maxaveragebitrate={SCREEN_SOUND_BITRATE}"
    );
    let music = music.map(|mid| format!("a=mid:{mid}"));
    sections(sdp)
        .map(|section| {
            let is_music = music
                .as_deref()
                .is_some_and(|line| section.lines().any(|l| l.trim_end() == line));
            opus_settings(section, if is_music { &stereo } else { &voice })
        })
        .collect()
}

/// Opus decoders are set up from our own description, and without `stereo=1`
/// they decode a shared screen's stereo sound as mono. Voices are mono
/// anyway, so every receiving section can say it.
fn stereo_receiving(sdp: &str) -> String {
    sections(sdp)
        .map(|section| {
            let receiving = section.lines().any(|l| l.trim_end() == "a=recvonly");
            let Some(pt) = opus_payload(section).filter(|_| receiving) else {
                return section.to_owned();
            };
            let fmtp = format!("a=fmtp:{pt} ");
            let rtpmap = format!("a=rtpmap:{pt} ");
            let has_fmtp = section.lines().any(|l| l.starts_with(&fmtp));
            section
                .split_inclusive('\n')
                .flat_map(|line| {
                    if let Some(params) = line.strip_prefix(&fmtp) {
                        let params = params.trim_end();
                        let params = params
                            .split(';')
                            .filter(|p| !p.trim().starts_with("stereo="))
                            .collect::<Vec<_>>()
                            .join(";");
                        return [Some(format!("{fmtp}{params};stereo=1\r\n")), None];
                    }
                    let added = (!has_fmtp && line.starts_with(&rtpmap))
                        .then(|| format!("{fmtp}stereo=1\r\n"));
                    [Some(line.to_owned()), added]
                })
                .flatten()
                .collect()
        })
        .collect()
}

/// The Opus payload number of one section, if it has Opus.
fn opus_payload(section: &str) -> Option<&str> {
    section.lines().find_map(|line| {
        let (pt, codec) = line.strip_prefix("a=rtpmap:")?.split_once(' ')?;
        codec
            .to_ascii_lowercase()
            .starts_with("opus/")
            .then_some(pt)
    })
}

/// The session part, then each media section (from one `m=` line to the next).
fn sections(sdp: &str) -> impl Iterator<Item = &str> {
    let mut starts = vec![0];
    let mut at = 0;
    for line in sdp.split_inclusive('\n') {
        if line.starts_with("m=") && at > 0 {
            starts.push(at);
        }
        at += line.len();
    }
    starts.push(sdp.len());
    let bounds: Vec<_> = starts.windows(2).map(|w| (w[0], w[1])).collect();
    bounds.into_iter().map(move |(from, to)| &sdp[from..to])
}

/// Replace the Opus format line of one section with `settings`.
fn opus_settings(section: &str, settings: &str) -> String {
    let Some(pt) = opus_payload(section) else {
        return section.to_owned();
    };
    let fmtp = format!("a=fmtp:{pt} ");
    let rtpmap = format!("a=rtpmap:{pt} ");
    section
        .split_inclusive('\n')
        .filter(|line| !line.starts_with(&fmtp))
        .flat_map(|line| {
            let settings = line
                .starts_with(&rtpmap)
                .then(|| format!("{fmtp}{settings}\r\n"));
            [Some(line.to_owned()), settings]
        })
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDP: &str = "v=0\r\na=candidate:1 1 udp 1 127.0.0.1 9 typ host\r\n\
        m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 opus/48000/2\r\n\
        a=fmtp:111 minptime=10;stereo=1\r\na=mid:0\r\n\
        m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 opus/48000/2\r\na=mid:1\r\n\
        m=video 9 UDP/TLS/RTP/SAVPF 108\r\na=mid:2\r\na=rtpmap:108 H264/90000\r\n";

    #[test]
    fn holes_are_counted_since_the_last_look() {
        let heard = |samples, made_up| Heard {
            samples,
            made_up,
            lost: 0,
        };
        assert_eq!(heard(96_000, 9_600).holes_since(&Heard::default()), 10);
        assert_eq!(heard(192_000, 9_600).holes_since(&heard(96_000, 9_600)), 0);
        // Nothing came since, or the section started anew.
        assert_eq!(heard(500, 5).holes_since(&heard(500, 5)), 0);
        assert_eq!(heard(0, 0).holes_since(&heard(96_000, 9_600)), 0);
    }

    #[test]
    fn placeholder_addresses_are_removed() {
        let sdp = without_candidates(SDP);
        assert!(!sdp.contains("candidate"));
        assert_eq!(sdp.lines().count(), SDP.lines().count() - 1);
    }

    #[test]
    fn every_opus_section_gets_voice_settings_once() {
        let sdp = opus_sdp(SDP, None);
        let settings: Vec<_> = sdp.lines().filter(|l| l.starts_with("a=fmtp:")).collect();
        let want = "a=fmtp:111 minptime=10;useinbandfec=1;usedtx=1;maxaveragebitrate=64000";
        assert_eq!(settings, [want, want]);
        assert_eq!(opus_sdp("v=0\r\n", None), "v=0\r\n");
        assert!(
            sdp.ends_with("a=rtpmap:108 H264/90000\r\n"),
            "video untouched"
        );
    }

    #[test]
    fn receiving_sections_accept_stereo() {
        let offer = "v=0\r\n\
            m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=sendonly\r\na=rtpmap:111 opus/48000/2\r\n\
            a=fmtp:111 minptime=10;useinbandfec=1\r\n\
            m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=recvonly\r\na=rtpmap:111 opus/48000/2\r\n\
            a=fmtp:111 minptime=10;useinbandfec=1\r\n\
            m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=recvonly\r\na=rtpmap:111 opus/48000/2\r\n";
        let fmtp: Vec<_> = stereo_receiving(offer)
            .lines()
            .filter(|l| l.starts_with("a=fmtp"))
            .map(str::to_owned)
            .collect();
        assert_eq!(
            fmtp,
            [
                "a=fmtp:111 minptime=10;useinbandfec=1",
                "a=fmtp:111 minptime=10;useinbandfec=1;stereo=1",
                "a=fmtp:111 stereo=1",
            ]
        );
    }

    #[test]
    fn only_constrained_baseline_h264_in_mode_1_is_used() {
        let format = |id: &str, mode| {
            format!("level-asymmetry-allowed=1;packetization-mode={mode};profile-level-id={id}")
        };
        assert!(is_relayed_h264(&format("42e01f", 1)));
        assert!(is_relayed_h264(&format("42e034", 1)), "any level");
        assert!(!is_relayed_h264(&format("42e01f", 0)));
        assert!(!is_relayed_h264(&format("640c34", 1)), "high profile");
        assert!(!is_relayed_h264(&format("42001f", 1)), "plain baseline");
        assert!(!is_relayed_h264(""));
    }

    #[test]
    fn the_screens_sound_gets_stereo_music_settings() {
        let sdp = opus_sdp(SDP, Some("1"));
        let settings: Vec<_> = sdp.lines().filter(|l| l.starts_with("a=fmtp:")).collect();
        assert_eq!(
            settings,
            [
                "a=fmtp:111 minptime=10;useinbandfec=1;usedtx=1;maxaveragebitrate=64000",
                "a=fmtp:111 stereo=1;sprop-stereo=1;useinbandfec=1;usedtx=0;maxaveragebitrate=128000",
            ]
        );
        // The second section had no format line; it gets one.
        assert_eq!(sdp.lines().count(), SDP.lines().count() + 1);
    }
}
