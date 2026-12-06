//! The WebRTC connection to the server: one outgoing audio section for the
//! microphone, one incoming section per other person in the channel.
//!
//! Sections are never removed, only reused: when someone leaves, the next
//! person to join is heard on their section.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use futures_util::StreamExt;
use libwebrtc::audio_source::AudioSourceOptions;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::audio_stream::native::NativeAudioStream;
use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::prelude::*;
use libwebrtc::stats::RtcStats;
use nerve_proto::{UserId, VoiceTrack};
use tokio::sync::mpsc;

use crate::devices::Playback;
use crate::{Controls, RATE, Update};

/// Discord's default quality. Opus at this rate is close to transparent for
/// one voice.
const VOICE_BITRATE: u64 = 64_000;
const STATS_EVERY: Duration = Duration::from_secs(2);

pub enum Command {
    People(Vec<UserId>),
    Answer { id: u32, sdp: String, port: u16 },
    VolumesChanged,
}

/// One incoming audio section.
struct Section {
    transceiver: RtpTransceiver,
    /// Its place in the mixer.
    slot: usize,
    user: Option<UserId>,
}

pub struct Connection {
    host: String,
    pc: PeerConnection,
    factory: PeerConnectionFactory,
    microphone: NativeAudioSource,
    states: mpsc::UnboundedReceiver<PeerConnectionState>,
    playback: Arc<Playback>,
    controls: Arc<Controls>,
    updates: mpsc::UnboundedSender<Update>,
    sections: Vec<Section>,
    last_offer: u32,
    /// An offer is waiting for its answer.
    waiting: bool,
    /// The people changed since the last offer.
    outdated: bool,
    found_server: bool,
}

impl Connection {
    pub fn new(
        host: &str,
        playback: Arc<Playback>,
        controls: Arc<Controls>,
        updates: mpsc::UnboundedSender<Update>,
    ) -> anyhow::Result<Self> {
        let factory = PeerConnectionFactory::default();
        let pc = factory
            .create_peer_connection(RtcConfiguration::default())
            .map_err(|e| anyhow!("creating the voice connection: {e:?}"))?;
        // Clean-up happens in `processing`, so WebRTC's own stays off.
        let microphone = NativeAudioSource::new(AudioSourceOptions::default(), RATE, 1, 0);
        let track = factory.create_audio_track("voice", microphone.clone());
        let transceiver = pc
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
        only_opus(&factory, &transceiver)?;

        let (state_tx, states) = mpsc::unbounded_channel();
        pc.on_connection_state_change(Some(Box::new(move |state| {
            let _ = state_tx.send(state);
        })));
        Ok(Self {
            host: host.trim_matches(['[', ']']).to_owned(),
            pc,
            factory,
            microphone,
            states,
            playback,
            controls,
            updates,
            sections: Vec::new(),
            last_offer: 0,
            waiting: false,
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
        loop {
            let result = tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => self.command(command).await,
                    None => break,
                },
                Some(state) = self.states.recv() => {
                    self.state_changed(state);
                    Ok(())
                }
                _ = stats.tick() => {
                    self.report_ping().await;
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
            Command::Answer { id, sdp, port } if self.waiting && id == self.last_offer => {
                self.waiting = false;
                self.accept(&sdp, port).await?;
                self.offer_if_needed().await
            }
            Command::Answer { .. } => Ok(()),
            Command::VolumesChanged => {
                let settings = self.controls.settings();
                let mut mixer = self.playback.mixer.lock().unwrap();
                for section in &self.sections {
                    if let Some(user) = section.user {
                        mixer.set_volume(section.slot, volume(&settings.volumes, user));
                    }
                }
                Ok(())
            }
        }
    }

    /// Give everyone a section. Returns whether anything changed.
    fn assign(&mut self, people: &[UserId]) -> anyhow::Result<bool> {
        let mut changed = false;
        for section in &mut self.sections {
            if section.user.is_some_and(|u| !people.contains(&u)) {
                section.user = None;
                changed = true;
            }
        }
        let settings = self.controls.settings();
        for &user in people {
            if self.sections.iter().any(|s| s.user == Some(user)) {
                continue;
            }
            let index = match self.sections.iter().position(|s| s.user.is_none()) {
                Some(free) => free,
                None => self.add_section()?,
            };
            let section = &mut self.sections[index];
            section.user = Some(user);
            let volume = volume(&settings.volumes, user);
            let mut mixer = self.playback.mixer.lock().unwrap();
            mixer.reset_slot(section.slot, volume);
            changed = true;
        }
        Ok(changed)
    }

    fn add_section(&mut self) -> anyhow::Result<usize> {
        let transceiver = self
            .pc
            .add_transceiver_for_media(
                MediaType::Audio,
                RtpTransceiverInit {
                    direction: RtpTransceiverDirection::RecvOnly,
                    stream_ids: vec![],
                    send_encodings: vec![],
                },
            )
            .map_err(|e| anyhow!("adding an incoming voice: {e:?}"))?;
        only_opus(&self.factory, &transceiver)?;
        let Some(MediaStreamTrack::Audio(track)) = transceiver.receiver().track() else {
            anyhow::bail!("incoming voice has no sound track");
        };
        let slot = self.playback.mixer.lock().unwrap().add_slot();
        let playback = self.playback.clone();
        tokio::spawn(async move {
            let mut stream = NativeAudioStream::new(track, RATE as i32, 1);
            while let Some(frame) = stream.next().await {
                playback.mixer.lock().unwrap().push(slot, &frame.data);
            }
        });
        self.sections.push(Section {
            transceiver,
            slot,
            user: None,
        });
        Ok(self.sections.len() - 1)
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
        });
        Ok(())
    }

    async fn accept(&mut self, sdp: &str, port: u16) -> anyhow::Result<()> {
        let sdp = opus_voice_sdp(&without_candidates(sdp));
        let answer = SessionDescription::parse(&sdp, SdpType::Answer)
            .map_err(|e| anyhow!("the server's voice answer: {e:?}"))?;
        self.pc
            .set_remote_description(answer)
            .await
            .map_err(|e| anyhow!("applying the voice answer: {e:?}"))?;
        if self.found_server {
            return Ok(());
        }
        let addresses: Vec<_> = tokio::net::lookup_host((self.host.as_str(), port))
            .await
            .with_context(|| format!("finding {}", self.host))?
            .collect();
        for (n, address) in addresses.iter().enumerate() {
            let line = format!(
                "candidate:{n} 1 udp {} {} {port} typ host",
                2_130_706_431 - n,
                address.ip()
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

    async fn report_ping(&self) {
        let Ok(stats) = self.pc.get_stats().await else {
            return;
        };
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
    }
}

impl Drop for Connection {
    /// Close first, whichever way this ends (hanging up, an error, or the app
    /// quitting mid-call): libwebrtc crashes when a section outlives a
    /// connection that was never closed.
    fn drop(&mut self) {
        self.pc.close();
        self.sections.clear();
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

fn volume(volumes: &std::collections::HashMap<UserId, f32>, user: UserId) -> f32 {
    volumes.get(&user).copied().unwrap_or(1.0)
}

/// The server's own idea of its address is a placeholder; we know better.
fn without_candidates(sdp: &str) -> String {
    sdp.split_inclusive('\n')
        .filter(|l| !l.starts_with("a=candidate:") && !l.starts_with("a=end-of-candidates"))
        .collect()
}

/// Ask for voice settings on every Opus section: error correction for lost
/// packets, (almost) nothing sent during silence, and a fixed quality.
fn opus_voice_sdp(sdp: &str) -> String {
    let Some(pt) = sdp.lines().find_map(|line| {
        let (pt, codec) = line.strip_prefix("a=rtpmap:")?.split_once(' ')?;
        codec
            .to_ascii_lowercase()
            .starts_with("opus/")
            .then_some(pt)
    }) else {
        return sdp.to_owned();
    };
    let fmtp = format!("a=fmtp:{pt} ");
    let rtpmap = format!("a=rtpmap:{pt} ");
    sdp.split_inclusive('\n')
        .filter(|line| !line.starts_with(&fmtp))
        .flat_map(|line| {
            let settings = line.starts_with(&rtpmap).then(|| {
                format!(
                    "{fmtp}minptime=10;useinbandfec=1;usedtx=1;maxaveragebitrate={VOICE_BITRATE}\r\n"
                )
            });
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
        m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 opus/48000/2\r\na=mid:1\r\n";

    #[test]
    fn placeholder_addresses_are_removed() {
        let sdp = without_candidates(SDP);
        assert!(!sdp.contains("candidate"));
        assert_eq!(sdp.lines().count(), SDP.lines().count() - 1);
    }

    #[test]
    fn every_opus_section_gets_voice_settings_once() {
        let sdp = opus_voice_sdp(SDP);
        let settings: Vec<_> = sdp.lines().filter(|l| l.starts_with("a=fmtp:")).collect();
        let want = "a=fmtp:111 minptime=10;useinbandfec=1;usedtx=1;maxaveragebitrate=64000";
        assert_eq!(settings, [want, want]);
        assert_eq!(opus_voice_sdp("v=0\r\n"), "v=0\r\n");
    }
}
