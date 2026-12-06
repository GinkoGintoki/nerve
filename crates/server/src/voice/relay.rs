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

use nerve_proto::{ChannelId, ServerEvent, UserId, VoiceEnd, VoiceTrack};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{Mid, Pt};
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
/// Opus always counts time in 48 kHz samples.
const OPUS_CLOCK: u128 = 48_000;
/// 20 ms, the usual Opus packet.
const OPUS_PACKET_SAMPLES: u32 = 960;

pub enum Command {
    Offer {
        session: SessionId,
        user: UserId,
        channel: ChannelId,
        id: u32,
        sdp: String,
        tracks: Vec<VoiceTrack>,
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
    rtc: Rtc,
    opus: Option<Pt>,
    /// Who is heard on which outgoing audio section.
    listening: HashMap<UserId, Mid>,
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
                self.peers.remove(&session);
            }
            Command::Offer {
                session,
                user,
                channel,
                id,
                sdp,
                tracks,
                direct,
            } => {
                let peer = match self.peers.entry(session) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert(Peer::new(user, channel, self.port, &self.crypto))
                    }
                };
                match peer.accept(&sdp, &tracks) {
                    Ok(sdp) => {
                        let port = self.port;
                        let _ = direct.send(ServerEvent::VoiceAnswer { id, sdp, port });
                        self.drive(session);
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
            Instant::now(),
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

    /// Send everything a peer has pending and forward the sound it received.
    fn drive(&mut self, session: SessionId) {
        let Some(peer) = self.peers.get_mut(&session) else {
            return;
        };
        let mut heard = Vec::new();
        let result = peer.poll(&mut heard);
        let (speaker, channel) = (peer.user, peer.channel);
        if let Err(reason) = result {
            return self.lost(session, reason);
        }
        if heard.is_empty() {
            return;
        }

        let mut lost = Vec::new();
        for (&listener, peer) in &mut self.peers {
            if listener == session || peer.channel != channel {
                continue;
            }
            if peer.forward(session, speaker, &heard) {
                // What listeners send back is never audio, so `heard` stays empty.
                if let Err(reason) = peer.poll(&mut Vec::new()) {
                    lost.push((listener, reason));
                }
            }
        }
        for (session, reason) in lost {
            self.lost(session, reason);
        }
    }

    fn lost(&mut self, session: SessionId, reason: Lost) {
        if let Some(peer) = self.peers.remove(&session)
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
        port: u16,
        crypto: &Arc<str0m::crypto::CryptoProvider>,
    ) -> Self {
        let now = Instant::now();
        let mut rtc = Rtc::builder()
            .set_crypto_provider(crypto.clone())
            .set_ice_lite(true)
            .set_rtp_mode(true)
            .clear_codecs()
            .enable_opus(true, false)
            .build(now);
        for ip in [Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()] {
            let candidate = Candidate::host(local_address(ip, port), Protocol::Udp)
                .expect("a loopback address is a valid candidate");
            rtc.add_local_candidate(candidate);
        }
        Self {
            user,
            channel,
            rtc,
            opus: None,
            listening: HashMap::new(),
            routes: HashMap::new(),
            numbering: HashMap::new(),
            created: now,
            connected: false,
            timeout: now,
        }
    }

    /// Apply a (new) offer; returns the answer.
    fn accept(&mut self, sdp: &str, tracks: &[VoiceTrack]) -> anyhow::Result<String> {
        let offer = SdpOffer::from_sdp_string(sdp)?;
        let answer = self.rtc.sdp_api().accept_offer(offer)?;
        self.opus = self
            .rtc
            .codec_config()
            .params()
            .iter()
            .find(|p| p.spec().codec == Codec::Opus)
            .map(|p| p.pt());

        self.listening = tracks
            .iter()
            .map(|track| (track.user_id, Mid::from(track.mid.as_str())))
            .collect();
        Ok(answer.to_sdp_string())
    }

    /// Run str0m until it has nothing more to do for now.
    fn poll(&mut self, heard: &mut Vec<RtpPacket>) -> Result<(), Lost> {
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
                    Event::RtpPacket(packet) => heard.push(packet),
                    _ => {}
                },
                Err(err) => {
                    tracing::info!(user = self.user, "voice connection failed: {err}");
                    return Err(VoiceEnd::ConnectionLost);
                }
            }
        }
    }

    /// Queue `speaker`'s packets for this peer. False if it isn't listening.
    fn forward(&mut self, session: SessionId, speaker: UserId, packets: &[RtpPacket]) -> bool {
        let Some(opus) = self.opus.filter(|_| self.connected) else {
            return false;
        };
        let Some(&mid) = self.listening.get(&speaker) else {
            return false;
        };
        let mut api = self.rtc.direct_api();
        let Some(stream) = api.stream_tx_by_mid(mid, None) else {
            return false;
        };
        let numbering = self.numbering.entry(mid).or_default();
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
                    opus,
                    seq.into(),
                    time,
                    packet.timestamp,
                    packet.payload.clone(),
                )
                .marker(packet.header.marker),
            );
        }
        true
    }
}

/// Renumbers packets so one outgoing section looks like a single continuous
/// recording, even when the person heard on it changes or reconnects.
#[derive(Default)]
struct Rewrite {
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
    /// Outgoing (sequence number, timestamp) for an incoming packet, or `None`
    /// for a straggler from before this source's first packet.
    fn map(
        &mut self,
        key: (SessionId, Ssrc),
        seq: u64,
        time: u32,
        at: Instant,
    ) -> Option<(u64, u32)> {
        if self.current.as_ref().is_none_or(|s| s.key != key) {
            let (next_seq, next_time) = match &self.current {
                None => (1, 0),
                Some(old) => {
                    let gap = at.saturating_duration_since(old.last_at).as_micros();
                    let samples = (gap * OPUS_CLOCK / 1_000_000) as u32;
                    (
                        old.last_seq + 1,
                        old.last_time.wrapping_add(samples.max(OPUS_PACKET_SAMPLES)),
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
        let mut r = Rewrite::default();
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
}
