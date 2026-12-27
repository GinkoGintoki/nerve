//! The voice relay: receives each person's Opus packets over WebRTC and
//! forwards them, unchanged, to everyone who asked to hear that person.
//!
//! One task owns all peer connections; packets arrive from the UDP sockets in
//! `sockets` (one per address of this computer). str0m does the WebRTC
//! protocol work without any I/O of its own, so this file is the loop around
//! it: packets in, packets out, timers.
//!
//! ICE is simplified because clients always know where the server is (they are
//! already talking to it): the server is "ICE lite" with one placeholder local
//! address, and answers whichever address a client's packets come from,
//! through the socket they came in on. That works unchanged behind port
//! forwarding, VPNs and several network cards.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use nerve_proto::{ChannelId, OutgoingTrack, ServerEvent, TrackKind, UserId, VoiceEnd, VoiceTrack};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{KeyframeRequestKind, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::rtp::{RtpPacket, RtpWrite, Ssrc};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use super::sockets::{Datagram, RESCAN, Sockets};
use super::{Direct, SessionId, Voice};

/// Give up on a session whose first packets never arrive.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Packets waiting for the relay; beyond this the sockets' own buffers fill.
const QUEUE: usize = 1024;
/// How often a streamer is asked for a full picture at most, however many
/// viewers join or lose packets.
const KEYFRAME_EVERY: Duration = Duration::from_millis(300);
/// The one video format: H.264 constrained baseline, which every hardware
/// encoder and decoder supports. (Payload numbers as str0m's defaults.)
const H264_PT: u8 = 108;
const H264_RTX_PT: u8 = 109;
/// Constrained baseline (`42e0`) at level 5.2, enough for 1440p60 (which needs
/// 5.1). Encoders plan for the level they're told: at 3.1, meant for 720p,
/// Apple's expected 7 pictures a second at 1440p.
const H264_PROFILE: u32 = 0x42e034;

pub enum Command {
    Offer {
        session: SessionId,
        user: UserId,
        channel: ChannelId,
        id: u32,
        sdp: String,
        tracks: Vec<VoiceTrack>,
        sending: Vec<OutgoingTrack>,
        direct: Direct,
    },
    Remove(SessionId),
}

pub struct Relay {
    sockets: Sockets,
    datagrams: mpsc::Receiver<Datagram>,
    port: u16,
    voice: Weak<Voice>,
    crypto: Arc<str0m::crypto::CryptoProvider>,
    peers: HashMap<SessionId, Peer>,
}

struct Peer {
    user: UserId,
    channel: ChannelId,
    direct: Direct,
    rtc: Rtc,
    opus: Option<Pt>,
    h264: Option<Pt>,
    /// What the client sends on each of its sections. Empty for clients from
    /// before screen sharing: then all they send is their voice.
    sending: HashMap<Mid, TrackKind>,
    /// Whose voice or stream goes out on which section.
    listening: HashMap<(UserId, TrackKind), Mid>,
    /// Who watches this person's stream, as last told to them.
    viewers: Option<Vec<UserId>>,
    /// When this person was last asked for a full picture.
    keyframe_asked: Option<Instant>,
    /// The socket each of the client's addresses reached us on.
    routes: HashMap<SocketAddr, Arc<UdpSocket>>,
    /// Packet numbering per section. Kept while nobody is heard on it: the
    /// client rejects numbers it has seen before, for as long as it's connected.
    numbering: HashMap<Mid, Rewrite>,
    created: Instant,
    connected: bool,
    /// When str0m next wants to be driven.
    timeout: Instant,
}

/// Why a peer has to go.
type Lost = VoiceEnd;

impl Relay {
    /// Listen on `listen`'s UDP port (see [`Sockets::bind`]). Needs a Tokio runtime.
    pub fn new(listen: SocketAddr, voice: Weak<Voice>) -> std::io::Result<Self> {
        let (received, datagrams) = mpsc::channel(QUEUE);
        Ok(Self {
            sockets: Sockets::bind(listen, received)?,
            datagrams,
            port: listen.port(),
            voice,
            crypto: Arc::new(str0m::crypto::from_feature_flags()),
            peers: HashMap::new(),
        })
    }

    pub async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        let mut rescan = tokio::time::interval_at((Instant::now() + RESCAN).into(), RESCAN);
        rescan.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let wake = self
                .peers
                .values()
                .map(|p| p.timeout)
                .min()
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
            tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => self.command(command),
                    None => return, // the server is shutting down
                },
                Some(datagram) = self.datagrams.recv() => self.datagram(datagram),
                () = tokio::time::sleep_until(wake.into()) => self.timers(),
                _ = rescan.tick(), if self.sockets.follows_changes() => self.sockets.rescan(),
            }
        }
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Remove(session) => {
                self.remove(session);
            }
            Command::Offer {
                session,
                user,
                channel,
                id,
                sdp,
                tracks,
                sending,
                direct,
            } => {
                let peer = match self.peers.entry(session) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert(Peer::new(user, channel, direct, self.port, &self.crypto))
                    }
                };
                match peer.accept(&sdp, &tracks, &sending) {
                    Ok((sdp, new_streams)) => {
                        let port = self.port;
                        let answer = ServerEvent::VoiceAnswer { id, sdp, port };
                        let _ = peer.direct.send(answer);
                        self.drive(session);
                        // A new viewer needs a full picture to start from.
                        // That goes out first: whoever sends nothing until
                        // told of a viewer then starts with one.
                        self.ask_for_keyframes(channel, &new_streams);
                        self.timers();
                        self.tell_viewers(channel);
                    }
                    Err(err) => {
                        tracing::warn!(user, "voice offer rejected: {err:#}");
                        self.lost(session, VoiceEnd::Failed);
                    }
                }
            }
        }
    }

    fn datagram(&mut self, datagram: Datagram) {
        let source = datagram.from;
        let Ok(contents) = datagram.data.as_slice().try_into() else {
            return;
        };
        let input = Input::Receive(
            datagram.at,
            Receive {
                proto: Protocol::Udp,
                source,
                destination: local_address(source.ip(), self.port),
                contents,
            },
        );
        let Some((&session, peer)) = self
            .peers
            .iter_mut()
            .find(|(_, peer)| peer.rtc.accepts(&input))
        else {
            return; // stray packets from a session that just ended
        };
        match peer.routes.get(&source) {
            Some(socket) if Arc::ptr_eq(socket, &datagram.socket) => {}
            _ => {
                peer.routes.insert(source, datagram.socket.clone());
            }
        }
        if let Err(err) = peer.rtc.handle_input(input) {
            tracing::debug!(user = peer.user, "voice packet: {err}");
        }
        self.drive(session);
    }

    fn timers(&mut self) {
        let now = Instant::now();
        let due: Vec<_> = self
            .peers
            .iter()
            .filter(|(_, p)| p.timeout <= now)
            .map(|(s, _)| *s)
            .collect();
        for session in due {
            if let Some(peer) = self.peers.get_mut(&session) {
                let _ = peer.rtc.handle_input(Input::Timeout(now));
            }
            self.drive(session);
        }
    }

    /// Send everything a peer has pending and forward the sound and pictures
    /// it sent.
    fn drive(&mut self, session: SessionId) {
        let Some(peer) = self.peers.get_mut(&session) else {
            return;
        };
        let mut polled = Polled::default();
        let result = peer.poll(&mut polled);
        let (speaker, channel) = (peer.user, peer.channel);
        if let Err(reason) = result {
            return self.lost(session, reason);
        }
        self.ask_for_keyframes(channel, &polled.keyframe_wanted);
        if polled.heard.is_empty() {
            return;
        }

        let mut lost = Vec::new();
        for (&listener, peer) in &mut self.peers {
            if listener == session || peer.channel != channel {
                continue;
            }
            let mut forwarded = false;
            for (kind, packets) in &polled.heard {
                forwarded |= peer.forward(session, speaker, *kind, packets);
            }
            // Only incoming packets make str0m report anything; after writing
            // there are only packets to send.
            if forwarded && let Err(reason) = peer.poll(&mut Polled::default()) {
                lost.push((listener, reason));
            }
        }
        for (session, reason) in lost {
            self.lost(session, reason);
        }
    }

    /// Ask these people in `channel` for a full picture of their stream; it
    /// goes out the next time their connection is driven.
    fn ask_for_keyframes(&mut self, channel: ChannelId, streamers: &[UserId]) {
        for peer in self.peers.values_mut() {
            if peer.channel == channel && streamers.contains(&peer.user) {
                peer.ask_for_keyframe();
            }
        }
    }

    /// Tell the people in `channel` who send a stream who watches it, unless
    /// they know.
    fn tell_viewers(&mut self, channel: ChannelId) {
        let mut viewers: HashMap<UserId, Vec<UserId>> = HashMap::new();
        for peer in self.peers.values().filter(|p| p.channel == channel) {
            for (streamer, kind) in peer.listening.keys() {
                if *kind == TrackKind::Screen && *streamer != peer.user {
                    viewers.entry(*streamer).or_default().push(peer.user);
                }
            }
        }
        for peer in self.peers.values_mut().filter(|p| p.channel == channel) {
            if !peer.sending.values().any(|k| *k == TrackKind::Screen) {
                continue;
            }
            let mut viewers = viewers.remove(&peer.user).unwrap_or_default();
            viewers.sort_unstable();
            if peer.viewers.as_ref() != Some(&viewers) {
                peer.viewers = Some(viewers.clone());
                let _ = peer.direct.send(ServerEvent::VoiceViewers { viewers });
            }
        }
    }

    fn remove(&mut self, session: SessionId) -> Option<Peer> {
        let peer = self.peers.remove(&session)?;
        self.tell_viewers(peer.channel);
        Some(peer)
    }

    fn lost(&mut self, session: SessionId, reason: Lost) {
        if let Some(peer) = self.remove(session)
            && let Some(voice) = self.voice.upgrade()
        {
            voice.ended(peer.user, session, reason);
        }
    }
}

/// The placeholder address this server has in ICE terms, per IP version.
fn local_address(peer: IpAddr, port: u16) -> SocketAddr {
    match peer {
        IpAddr::V4(_) => (Ipv4Addr::LOCALHOST, port).into(),
        IpAddr::V6(_) => (Ipv6Addr::LOCALHOST, port).into(),
    }
}

impl Peer {
    fn new(
        user: UserId,
        channel: ChannelId,
        direct: Direct,
        port: u16,
        crypto: &Arc<str0m::crypto::CryptoProvider>,
    ) -> Self {
        let now = Instant::now();
        let mut config = Rtc::builder()
            .set_crypto_provider(crypto.clone())
            .set_ice_lite(true)
            .set_rtp_mode(true)
            .clear_codecs()
            .enable_opus(true, false);
        config.codec_config().add_h264(
            H264_PT.into(),
            Some(H264_RTX_PT.into()),
            true,
            H264_PROFILE,
        );
        let mut rtc = config.build(now);
        for ip in [Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()] {
            let candidate = Candidate::host(local_address(ip, port), Protocol::Udp)
                .expect("a loopback address is a valid candidate");
            rtc.add_local_candidate(candidate);
        }
        Self {
            user,
            channel,
            direct,
            rtc,
            opus: None,
            h264: None,
            sending: HashMap::new(),
            listening: HashMap::new(),
            viewers: None,
            keyframe_asked: None,
            routes: HashMap::new(),
            numbering: HashMap::new(),
            created: now,
            connected: false,
            timeout: now,
        }
    }

    /// Apply a (new) offer. Returns the answer, and whose streams this client
    /// newly watches.
    fn accept(
        &mut self,
        sdp: &str,
        tracks: &[VoiceTrack],
        sending: &[OutgoingTrack],
    ) -> anyhow::Result<(String, Vec<UserId>)> {
        let offer = SdpOffer::from_sdp_string(sdp)?;
        let answer = self.rtc.sdp_api().accept_offer(offer)?;
        let pt = |codec| {
            self.rtc
                .codec_config()
                .params()
                .iter()
                .find(|p| p.spec().codec == codec)
                .map(|p| p.pt())
        };
        self.opus = pt(Codec::Opus);
        self.h264 = pt(Codec::H264);

        self.sending = sending
            .iter()
            .map(|track| (Mid::from(track.mid.as_str()), track.kind))
            .collect();
        let listening: HashMap<_, _> = tracks
            .iter()
            .map(|track| ((track.user_id, track.kind), Mid::from(track.mid.as_str())))
            .collect();
        let new_streams = listening
            .iter()
            .filter(|(key, mid)| key.1 == TrackKind::Screen && self.listening.get(key) != Some(mid))
            .map(|((user, _), _)| *user)
            .collect();
        self.listening = listening;
        Ok((answer.to_sdp_string(), new_streams))
    }

    /// What arrives on the section with this stream, if anyone may hear it.
    fn kind_of(&mut self, ssrc: Ssrc) -> Option<TrackKind> {
        let mid = self.rtc.direct_api().stream_rx(&ssrc)?.mid();
        if self.sending.is_empty() {
            return Some(TrackKind::Voice);
        }
        self.sending.get(&mid).copied()
    }

    fn ask_for_keyframe(&mut self) {
        let now = Instant::now();
        if self
            .keyframe_asked
            .is_some_and(|at| now.duration_since(at) < KEYFRAME_EVERY)
        {
            return;
        }
        let Some(mid) = self
            .sending
            .iter()
            .find(|(_, kind)| **kind == TrackKind::Screen)
            .map(|(mid, _)| *mid)
        else {
            return;
        };
        if let Some(stream) = self.rtc.direct_api().stream_rx_by_mid(mid, None) {
            stream.request_keyframe(KeyframeRequestKind::Pli);
            self.keyframe_asked = Some(now);
            self.timeout = now;
        }
    }

    /// Run str0m until it has nothing more to do for now.
    fn poll(&mut self, polled: &mut Polled) -> Result<(), Lost> {
        loop {
            if !self.rtc.is_alive() {
                return Err(VoiceEnd::ConnectionLost);
            }
            match self.rtc.poll_output() {
                Ok(Output::Timeout(at)) => {
                    self.timeout = at;
                    if !self.connected {
                        let deadline = self.created + CONNECT_TIMEOUT;
                        if Instant::now() >= deadline {
                            return Err(VoiceEnd::NeverConnected);
                        }
                        self.timeout = at.min(deadline);
                    }
                    return Ok(());
                }
                Ok(Output::Transmit(packet)) => {
                    // str0m only ever sends to addresses it heard from.
                    let Some(socket) = self.routes.get(&packet.destination) else {
                        tracing::debug!(to = %packet.destination, "voice send: no route");
                        continue;
                    };
                    match socket.try_send_to(&packet.contents, packet.destination) {
                        Ok(_) => {}
                        // A full send buffer drops the packet, like any busy router.
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {}
                        Err(err) => tracing::debug!(to = %packet.destination, "voice send: {err}"),
                    }
                }
                Ok(Output::Event(event)) => match event {
                    Event::Connected => self.connected = true,
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected)
                        if self.connected =>
                    {
                        return Err(VoiceEnd::ConnectionLost);
                    }
                    Event::RtpPacket(packet) => {
                        if let Some(kind) = self.kind_of(packet.header.ssrc) {
                            polled.add(kind, packet);
                        }
                    }
                    // A viewer lost packets for good, or its picture broke.
                    Event::KeyframeRequest(request) => {
                        let streamer = self.listening.iter().find(|((_, kind), mid)| {
                            *kind == TrackKind::Screen && **mid == request.mid
                        });
                        if let Some(((user, _), _)) = streamer {
                            polled.keyframe_wanted.push(*user);
                        }
                    }
                    _ => {}
                },
                Err(err) => {
                    tracing::info!(user = self.user, "voice connection failed: {err}");
                    return Err(VoiceEnd::ConnectionLost);
                }
            }
        }
    }

    /// Queue `speaker`'s packets of this kind for this peer. False if it isn't
    /// listening.
    fn forward(
        &mut self,
        session: SessionId,
        speaker: UserId,
        kind: TrackKind,
        packets: &[RtpPacket],
    ) -> bool {
        let pt = match kind {
            TrackKind::Voice | TrackKind::ScreenSound => self.opus,
            TrackKind::Screen => self.h264,
        };
        let Some(pt) = pt.filter(|_| self.connected) else {
            return false;
        };
        let Some(&mid) = self.listening.get(&(speaker, kind)) else {
            return false;
        };
        let mut api = self.rtc.direct_api();
        let Some(stream) = api.stream_tx_by_mid(mid, None) else {
            return false;
        };
        let numbering = self
            .numbering
            .entry(mid)
            .or_insert_with(|| Rewrite::new(Clock::of(kind)));
        for packet in packets {
            let source = (session, packet.header.ssrc);
            let Some((seq, time)) = numbering.map(
                source,
                *packet.seq_no,
                packet.header.timestamp,
                packet.timestamp,
            ) else {
                continue;
            };
            stream.write_rtp(
                RtpWrite::new(
                    pt,
                    seq.into(),
                    time,
                    packet.timestamp,
                    packet.payload.clone(),
                )
                .marker(packet.header.marker)
                // Video can be resent when lost; old sound is useless.
                .nackable(kind == TrackKind::Screen),
            );
        }
        true
    }
}

/// What one poll of a connection brought.
#[derive(Default)]
struct Polled {
    /// Packets received, by kind.
    heard: Vec<(TrackKind, Vec<RtpPacket>)>,
    /// People whose stream a viewer needs a full picture of.
    keyframe_wanted: Vec<UserId>,
}

impl Polled {
    fn add(&mut self, kind: TrackKind, packet: RtpPacket) {
        match self.heard.iter_mut().find(|(k, _)| *k == kind) {
            Some((_, packets)) => packets.push(packet),
            None => self.heard.push((kind, vec![packet])),
        }
    }
}

/// How a kind of media counts time.
#[derive(Clone, Copy)]
struct Clock {
    /// Ticks per second.
    rate: u128,
    /// The smallest step between two packets of different sources: one
    /// 20 ms Opus packet, or one frame at 60 fps.
    min_step: u32,
    /// Stands still while the sender has nothing to send: WebRTC counts sound
    /// by how much of it there was, but pictures by the time.
    stands_still: bool,
}

/// Sound that comes after this long without any was paused, not late.
const PAUSED: Duration = Duration::from_millis(500);

impl Clock {
    const OPUS: Clock = Clock {
        rate: 48_000,
        min_step: 960,
        stands_still: true,
    };
    const VIDEO: Clock = Clock {
        rate: 90_000,
        min_step: 1_500,
        stands_still: false,
    };

    fn of(kind: TrackKind) -> Clock {
        match kind {
            TrackKind::Voice | TrackKind::ScreenSound => Clock::OPUS,
            TrackKind::Screen => Clock::VIDEO,
        }
    }
}

/// Renumbers packets so one outgoing section looks like a single continuous
/// recording, even when the person heard on it changes or reconnects.
struct Rewrite {
    clock: Clock,
    current: Option<Source>,
}

struct Source {
    key: (SessionId, Ssrc),
    first_seq: u64,
    seq_offset: u64,
    time_offset: u32,
    last_seq: u64,
    last_time: u32,
    last_at: Instant,
}

impl Rewrite {
    fn new(clock: Clock) -> Self {
        Self {
            clock,
            current: None,
        }
    }

    /// Outgoing (sequence number, timestamp) for an incoming packet, or `None`
    /// for a straggler from before this source's first packet.
    ///
    /// A pause has to show in the timestamps. Otherwise the listener's WebRTC
    /// takes the next packet for a very late one, and from then on plays
    /// everything up to a second later, in case that happens again.
    fn map(
        &mut self,
        key: (SessionId, Ssrc),
        seq: u64,
        time: u32,
        at: Instant,
    ) -> Option<(u64, u32)> {
        let continues = |s: &Source| {
            let paused = at.saturating_duration_since(s.last_at) > PAUSED;
            s.key == key && !(paused && self.clock.stands_still)
        };
        if !self.current.as_ref().is_some_and(continues) {
            let (next_seq, next_time) = match &self.current {
                None => (1, 0),
                Some(old) => {
                    let gap = at.saturating_duration_since(old.last_at).as_micros();
                    let ticks = (gap * self.clock.rate / 1_000_000) as u32;
                    (
                        old.last_seq + 1,
                        old.last_time.wrapping_add(ticks.max(self.clock.min_step)),
                    )
                }
            };
            self.current = Some(Source {
                key,
                first_seq: seq,
                seq_offset: next_seq,
                time_offset: next_time.wrapping_sub(time),
                last_seq: next_seq,
                last_time: next_time,
                last_at: at,
            });
        }
        let source = self.current.as_mut().expect("set above");
        let seq = seq.checked_sub(source.first_seq)? + source.seq_offset;
        let time = time.wrapping_add(source.time_offset);
        if seq >= source.last_seq {
            source.last_seq = seq;
            source.last_time = time;
            source.last_at = at;
        }
        Some((seq, time))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_continues_across_speakers() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut r = Rewrite::new(Clock::OPUS);
        let ana = (1, Ssrc::from(10));
        let bob = (2, Ssrc::from(20));

        // Starts at 1, whatever the source's own numbers are, and keeps gaps.
        assert_eq!(r.map(ana, 500, 9_000, at(0)), Some((1, 0)));
        assert_eq!(r.map(ana, 501, 9_960, at(20)), Some((2, 960)));
        assert_eq!(r.map(ana, 503, 11_880, at(60)), Some((4, 2_880)));
        // A late packet keeps its place; one from before the start is dropped.
        assert_eq!(r.map(ana, 502, 10_920, at(61)), Some((3, 1_920)));
        assert_eq!(r.map(ana, 499, 8_040, at(62)), None);

        // Someone else takes the section 100 ms later: numbers go on from there.
        assert_eq!(r.map(bob, 7, u32::MAX - 100, at(160)), Some((5, 7_680)));
        assert_eq!(r.map(bob, 8, 859, at(180)), Some((6, 8_640)));

        // The same person with a new connection counts as a new source.
        let bob_again = (3, Ssrc::from(20));
        let (seq, time) = r.map(bob_again, 1, 1, at(180)).unwrap();
        assert_eq!((seq, time), (7, 8_640 + 960), "at least one packet later");
    }

    #[test]
    fn a_pause_takes_as_long_for_the_listener() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let ana = (1, Ssrc::from(10));

        // The sender's clock for sound stood still for 1.5 s.
        let mut sound = Rewrite::new(Clock::OPUS);
        assert_eq!(sound.map(ana, 500, 9_000, at(0)), Some((1, 0)));
        assert_eq!(sound.map(ana, 501, 9_960, at(1_500)), Some((2, 72_000)));
        assert_eq!(sound.map(ana, 502, 10_920, at(1_520)), Some((3, 72_960)));
        // One that was just late keeps its time.
        assert_eq!(sound.map(ana, 503, 11_880, at(1_900)), Some((4, 73_920)));

        // The one for pictures went on by itself, and lost packets that are
        // sent again still fit in.
        let mut picture = Rewrite::new(Clock::VIDEO);
        assert_eq!(picture.map(ana, 500, 9_000, at(0)), Some((1, 0)));
        assert_eq!(
            picture.map(ana, 502, 144_000, at(1_500)),
            Some((3, 135_000))
        );
        assert_eq!(picture.map(ana, 501, 9_000, at(1_510)), Some((2, 0)));
    }
}
