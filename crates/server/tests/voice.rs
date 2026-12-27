//! Voice channels end to end: membership over the gateway, and real WebRTC
//! clients (str0m again, on the other side) whose packets the server relays.

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use common::{Gateway, Server};
use nerve_proto::{
    AuthResponse, ChannelId, ClientEvent, OutgoingTrack, ServerEvent, TrackKind, UserId, VoiceEnd,
    VoiceState, VoiceTrack,
};
use serde_json::json;
use str0m::change::SdpAnswer;
use str0m::format::Codec;
use str0m::media::{Direction, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::rtp::RtpWrite;
use str0m::{Candidate, Event, Input, Output, Rtc};
use tokio::net::UdpSocket;

async fn voice_channel(s: &Server, token: &str) -> ChannelId {
    let (_, channels) = s.get("/api/channels", Some(token)).await;
    let channels = channels.as_array().unwrap();
    let voice = channels.iter().find(|c| c["kind"] == "voice").unwrap();
    voice["id"].as_i64().unwrap()
}

fn join(channel_id: ChannelId) -> ClientEvent {
    ClientEvent::VoiceJoin {
        channel_id,
        muted: false,
        deafened: false,
    }
}

fn is_state(user: UserId) -> impl Fn(&ServerEvent) -> bool {
    move |e| matches!(e, ServerEvent::VoiceState { state } if state.user_id == user)
}

/// One person in voice: a gateway connection plus a WebRTC peer.
struct Talker {
    id: UserId,
    gw: Gateway,
    rtc: Rtc,
    socket: UdpSocket,
    mic: Option<Mid>,
    /// Sections this client receives on, by the person heard there.
    hears: HashMap<UserId, Mid>,
    offers: u32,
    connected: bool,
    sent: u64,
    /// (mid, sequence number, timestamp, payload) of every packet received.
    got: Vec<(Mid, u64, u32, Vec<u8>)>,
}

impl Talker {
    async fn new(s: &Server, who: &AuthResponse, channel: ChannelId) -> Self {
        let (mut gw, _) = s.gateway(&who.token).await;
        gw.send(&join(channel)).await;
        gw.expect(is_state(who.user.id)).await;
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut rtc = Rtc::builder()
            .set_crypto_provider(std::sync::Arc::new(str0m::crypto::from_feature_flags()))
            .set_rtp_mode(true)
            .clear_codecs()
            .enable_opus(true, false)
            .build(Instant::now());
        let local = socket.local_addr().unwrap();
        rtc.add_local_candidate(Candidate::host(local, Protocol::Udp).unwrap());
        Self {
            id: who.user.id,
            gw,
            rtc,
            socket,
            mic: None,
            hears: HashMap::new(),
            offers: 0,
            connected: false,
            sent: 0,
            got: Vec::new(),
        }
    }

    /// Offer the microphone plus a section per person in `people`, and apply
    /// the server's answer.
    async fn listen_to(&mut self, people: &[UserId]) {
        let mut change = self.rtc.sdp_api();
        if self.mic.is_none() {
            let dir = Direction::SendOnly;
            self.mic = Some(change.add_media(MediaKind::Audio, dir, None, None, None));
        }
        for user in people {
            self.hears.entry(*user).or_insert_with(|| {
                change.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None)
            });
        }
        let (offer, pending) = change.apply().expect("something changed");
        let tracks = self
            .hears
            .iter()
            .map(|(user, mid)| VoiceTrack {
                mid: mid.to_string(),
                user_id: *user,
                kind: TrackKind::Voice,
            })
            .collect();
        self.offers += 1;
        self.gw
            .send(&ClientEvent::VoiceOffer {
                id: self.offers,
                sdp: offer.to_sdp_string(),
                tracks,
                sending: vec![],
            })
            .await;
        let answer = self
            .gw
            .expect(|e| matches!(e, ServerEvent::VoiceAnswer { .. }))
            .await;
        let ServerEvent::VoiceAnswer { id, sdp, port } = answer else {
            unreachable!()
        };
        assert_eq!(id, self.offers);
        let answer = SdpAnswer::from_sdp_string(&sdp).unwrap();
        self.rtc.sdp_api().accept_answer(pending, answer).unwrap();
        let server: SocketAddr = ([127, 0, 0, 1], port).into();
        self.rtc
            .add_remote_candidate(Candidate::host(server, Protocol::Udp).unwrap());
    }

    fn poll(&mut self) -> Instant {
        loop {
            match self.rtc.poll_output().unwrap() {
                Output::Timeout(at) => return at,
                Output::Transmit(t) => {
                    let _ = self.socket.try_send_to(&t.contents, t.destination);
                }
                Output::Event(Event::Connected) => self.connected = true,
                Output::Event(Event::RtpPacket(p)) => {
                    let mid = p.header.ext_vals.mid;
                    let mid = mid.unwrap_or_else(|| {
                        let mut api = self.rtc.direct_api();
                        api.stream_rx(&p.header.ssrc).unwrap().mid()
                    });
                    self.got
                        .push((mid, *p.seq_no, p.header.timestamp, p.payload.to_vec()));
                }
                Output::Event(_) => {}
            }
        }
    }

    /// Run the WebRTC side for `time`.
    async fn run(&mut self, time: Duration) {
        let end = Instant::now() + time;
        let mut buf = [0u8; 2048];
        loop {
            let wake = self.poll().min(end);
            let input = tokio::select! {
                r = self.socket.recv_from(&mut buf) => {
                    let (len, source) = r.unwrap();
                    let contents = buf[..len].try_into().unwrap();
                    let destination = self.socket.local_addr().unwrap();
                    Input::Receive(Instant::now(), Receive {
                        proto: Protocol::Udp, source, destination, contents,
                    })
                }
                () = tokio::time::sleep_until(wake.into()) => Input::Timeout(Instant::now()),
            };
            self.rtc.handle_input(input).unwrap();
            if Instant::now() >= end {
                self.poll();
                return;
            }
        }
    }

    /// Send one 20 ms "Opus" packet; the relay never looks inside.
    fn talk(&mut self, payload: &[u8]) {
        let params = self.rtc.codec_config().params();
        let opus = params.iter().find(|p| p.spec().codec == Codec::Opus);
        let pt = opus.unwrap().pt();
        let mic = self.mic.unwrap();
        let mut api = self.rtc.direct_api();
        let stream = api.stream_tx_by_mid(mic, None).unwrap();
        self.sent += 1;
        let (seq, time) = (1000 + self.sent, (self.sent * 960) as u32);
        stream.write_rtp(RtpWrite::new(pt, seq.into(), time, Instant::now(), payload));
    }

    fn heard_from(&self, user: UserId) -> Vec<String> {
        let mid = self.hears[&user];
        self.got
            .iter()
            .filter(|(m, ..)| *m == mid)
            .map(|(.., payload)| String::from_utf8(payload.clone()).unwrap())
            .collect()
    }
}

async fn run_all(talkers: &mut [&mut Talker], time: Duration) {
    futures_util::future::join_all(talkers.iter_mut().map(|t| t.run(time))).await;
}

async fn connect_all(talkers: &mut [&mut Talker]) {
    let start = Instant::now();
    while !talkers.iter().all(|t| t.connected) {
        assert!(start.elapsed() < Duration::from_secs(5), "not connected");
        run_all(talkers, Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn sound_reaches_exactly_the_people_who_asked_for_it() {
    let s = common::start().await;
    let owner = s.owner().await;
    let bob = s.member(&owner.token, "bob").await;
    let cat = s.member(&owner.token, "cat").await;
    let voice = voice_channel(&s, &owner.token).await;
    let (_, other) = s
        .post(
            "/api/channels",
            Some(&owner.token),
            json!({"name": "Other", "kind": "voice"}),
        )
        .await;

    let mut ana = Talker::new(&s, &owner, voice).await;
    let mut bob = Talker::new(&s, &bob, voice).await;
    let mut cat = Talker::new(&s, &cat, other["id"].as_i64().unwrap()).await;
    ana.listen_to(&[bob.id]).await;
    bob.listen_to(&[ana.id]).await;
    // Cat asks for Ana too, but sits in another channel.
    cat.listen_to(&[ana.id]).await;
    connect_all(&mut [&mut ana, &mut bob, &mut cat]).await;

    for n in 0..10 {
        ana.talk(format!("ana {n}").as_bytes());
        bob.talk(format!("bob {n}").as_bytes());
        run_all(
            &mut [&mut ana, &mut bob, &mut cat],
            Duration::from_millis(20),
        )
        .await;
    }
    run_all(
        &mut [&mut ana, &mut bob, &mut cat],
        Duration::from_millis(100),
    )
    .await;

    let expected = |name: &str| (0..10).map(|n| format!("{name} {n}")).collect::<Vec<_>>();
    assert_eq!(bob.heard_from(ana.id), expected("ana"));
    assert_eq!(ana.heard_from(bob.id), expected("bob"));
    assert!(cat.got.is_empty(), "other channels hear nothing");
    // Packet numbers are renewed but continuous, and time keeps its pace.
    let numbers: Vec<_> = bob
        .got
        .iter()
        .map(|(_, seq, time, _)| (*seq, *time))
        .collect();
    assert_eq!(numbers[0], (1, 0));
    assert_eq!(numbers[9], (10, 9 * 960));
}

#[tokio::test]
async fn late_joiners_are_added_to_a_running_call() {
    let s = common::start().await;
    let owner = s.owner().await;
    let bob = s.member(&owner.token, "bob").await;
    let cat = s.member(&owner.token, "cat").await;
    let voice = voice_channel(&s, &owner.token).await;

    let mut ana = Talker::new(&s, &owner, voice).await;
    let mut bob = Talker::new(&s, &bob, voice).await;
    ana.listen_to(&[bob.id]).await;
    bob.listen_to(&[ana.id]).await;
    connect_all(&mut [&mut ana, &mut bob]).await;

    let mut cat = Talker::new(&s, &cat, voice).await;
    ana.gw.expect(is_state(cat.id)).await;
    cat.listen_to(&[ana.id, bob.id]).await;
    ana.listen_to(&[cat.id]).await; // renegotiates the existing connection
    connect_all(&mut [&mut ana, &mut bob, &mut cat]).await;

    for t in [&mut ana, &mut bob, &mut cat] {
        let text = format!("from {}", t.id);
        t.talk(text.as_bytes());
    }
    run_all(
        &mut [&mut ana, &mut bob, &mut cat],
        Duration::from_millis(200),
    )
    .await;
    assert_eq!(ana.heard_from(cat.id), [format!("from {}", cat.id)]);
    assert_eq!(ana.heard_from(bob.id), [format!("from {}", bob.id)]);
    assert_eq!(cat.heard_from(ana.id), [format!("from {}", ana.id)]);
    assert_eq!(cat.heard_from(bob.id), [format!("from {}", bob.id)]);
    assert_eq!(bob.got.len(), 1, "bob never asked for cat");

    // Cat's app dies: after a while the server notices and tells everyone.
    let cat_id = cat.id;
    drop(cat.rtc);
    drop(cat.socket);
    let start = Instant::now();
    let left = ana.gw.wait_for(
        Duration::from_secs(40),
        |e| matches!(e, ServerEvent::VoiceLeft { user_id } if *user_id == cat_id),
    );
    let keep_alive = async {
        loop {
            bob.run(Duration::from_millis(50)).await;
        }
    };
    tokio::select! {
        _ = left => {}
        () = keep_alive => {}
    }
    println!("silent connection dropped after {:?}", start.elapsed());
}

#[tokio::test]
async fn everyone_sees_who_is_in_voice() {
    let s = common::start().await;
    let owner = s.owner().await;
    let bob = s.member(&owner.token, "bob").await;
    let voice = voice_channel(&s, &owner.token).await;
    let text = s.general(&owner.token).await;
    let (mut a, _) = s.gateway(&owner.token).await;
    let (mut b, _) = s.gateway(&bob.token).await;
    let state = |muted, deafened| VoiceState {
        user_id: owner.user.id,
        channel_id: voice,
        muted,
        deafened,
        stream: None,
    };

    // Joining something that isn't a voice channel is refused.
    for channel in [text, 9999] {
        a.send(&join(channel)).await;
        let ended = a
            .expect(|e| matches!(e, ServerEvent::VoiceEnded { .. }))
            .await;
        let reason = VoiceEnd::NoSuchChannel;
        assert_eq!(ended, ServerEvent::VoiceEnded { reason });
    }

    a.send(&join(voice)).await;
    let seen = b.expect(is_state(owner.user.id)).await;
    assert_eq!(
        seen,
        ServerEvent::VoiceState {
            state: state(false, false)
        }
    );
    let (_, ready) = s.gateway(&bob.token).await;
    let ServerEvent::Ready { voice: states, .. } = ready else {
        unreachable!()
    };
    assert_eq!(
        states,
        [state(false, false)],
        "newcomers get the full picture"
    );

    // Speaking shows; muting stops it, and a muted person can't "speak".
    let speaking = |on| ServerEvent::VoiceSpeaking {
        user_id: owner.user.id,
        speaking: on,
    };
    a.send(&ClientEvent::VoiceSpeaking { speaking: true }).await;
    a.send(&ClientEvent::VoiceSpeaking { speaking: true }).await; // no repeat
    assert_eq!(b.next().await, speaking(true));
    a.send(&ClientEvent::VoiceUpdate {
        muted: true,
        deafened: false,
    })
    .await;
    assert_eq!(
        b.next().await,
        ServerEvent::VoiceState {
            state: state(true, false)
        }
    );
    assert_eq!(b.next().await, speaking(false));
    a.send(&ClientEvent::VoiceSpeaking { speaking: true }).await;

    a.send(&ClientEvent::VoiceLeave).await;
    let left = ServerEvent::VoiceLeft {
        user_id: owner.user.id,
    };
    assert_eq!(b.next().await, left, "nothing in between");

    // Closing the app leaves the channel too.
    a.send(&join(voice)).await;
    b.expect(is_state(owner.user.id)).await;
    a.close().await;
    b.expect(|e| *e == left).await;
}

#[tokio::test]
async fn one_voice_session_per_person() {
    let s = common::start().await;
    let owner = s.owner().await;
    let voice = voice_channel(&s, &owner.token).await;
    let (mut laptop, _) = s.gateway(&owner.token).await;
    let (mut desktop, _) = s.gateway(&owner.token).await;

    laptop.send(&join(voice)).await;
    laptop.expect(is_state(owner.user.id)).await;
    desktop.send(&join(voice)).await;
    let ended = laptop
        .expect(|e| matches!(e, ServerEvent::VoiceEnded { .. }))
        .await;
    let reason = VoiceEnd::JoinedElsewhere;
    assert_eq!(ended, ServerEvent::VoiceEnded { reason });

    // The laptop's farewell must not end the desktop's session.
    laptop.send(&ClientEvent::VoiceLeave).await;
    laptop.close().await;
    let left = |e: &ServerEvent| matches!(e, ServerEvent::VoiceLeft { .. });
    desktop.expect_none(Duration::from_millis(300), left).await;

    // Deleting the channel does.
    let path = format!("/api/channels/{voice}");
    assert_eq!(s.delete(&path, Some(&owner.token)).await.0, 204);
    let ended = desktop
        .expect(|e| matches!(e, ServerEvent::VoiceEnded { .. }))
        .await;
    let reason = VoiceEnd::NoSuchChannel;
    assert_eq!(ended, ServerEvent::VoiceEnded { reason });
}

/// The answer tells streamers' encoders how much they may send, whatever
/// level they offered: Apple's plans for it (at 3.1 for 7 fps in 1440p).
#[tokio::test]
async fn streams_may_be_as_big_as_1440p60() {
    let s = common::start().await;
    let owner = s.owner().await;
    let voice = voice_channel(&s, &owner.token).await;
    let mut t = Talker::new(&s, &owner, voice).await;
    let mut builder = Rtc::builder()
        .set_crypto_provider(std::sync::Arc::new(str0m::crypto::from_feature_flags()))
        .set_rtp_mode(true)
        .clear_codecs();
    let (h264, resent, mode_1, level_3_1) = (96.into(), Some(97.into()), true, 0x42e01f);
    builder
        .codec_config()
        .add_h264(h264, resent, mode_1, level_3_1);
    t.rtc = builder.build(Instant::now());
    let mut change = t.rtc.sdp_api();
    change.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
    let (offer, _) = change.apply().unwrap();
    let (id, sdp, tracks, sending) = (1, offer.to_sdp_string(), vec![], vec![]);
    t.gw.send(&ClientEvent::VoiceOffer {
        id,
        sdp,
        tracks,
        sending,
    })
    .await;
    let answer = |e: &ServerEvent| matches!(e, ServerEvent::VoiceAnswer { .. });
    let ServerEvent::VoiceAnswer { sdp, .. } = t.gw.expect(answer).await else {
        unreachable!()
    };
    let (_, level) = sdp.split_once("profile-level-id=42e0").expect("H.264");
    let level = u8::from_str_radix(&level[..2], 16).unwrap();
    assert!(level >= 51, "level {}.{}", level / 10, level % 10);
}

/// Somebody whose offers have one video section, to send a stream or watch one.
struct OnScreen {
    id: UserId,
    gw: Gateway,
    sdp: String,
    mid: String,
    offers: u32,
}

impl OnScreen {
    async fn new(s: &Server, who: &AuthResponse, channel: ChannelId, way: Direction) -> Self {
        let (mut gw, _) = s.gateway(&who.token).await;
        gw.send(&join(channel)).await;
        gw.expect(is_state(who.user.id)).await;
        let mut builder = Rtc::builder()
            .set_crypto_provider(std::sync::Arc::new(str0m::crypto::from_feature_flags()))
            .set_rtp_mode(true)
            .clear_codecs();
        let (h264, resent, mode_1, level_5_2) = (96.into(), Some(97.into()), true, 0x42e034);
        builder
            .codec_config()
            .add_h264(h264, resent, mode_1, level_5_2);
        let mut rtc = builder.build(Instant::now());
        let mut change = rtc.sdp_api();
        let mid = change.add_media(MediaKind::Video, way, None, None, None);
        let (offer, _) = change.apply().unwrap();
        Self {
            id: who.user.id,
            gw,
            sdp: offer.to_sdp_string(),
            mid: mid.to_string(),
            offers: 0,
        }
    }

    async fn offer(&mut self, tracks: Vec<VoiceTrack>, sending: Vec<OutgoingTrack>) {
        self.offers += 1;
        let (id, sdp) = (self.offers, self.sdp.clone());
        self.gw
            .send(&ClientEvent::VoiceOffer {
                id,
                sdp,
                tracks,
                sending,
            })
            .await;
        let answer = |e: &ServerEvent| matches!(e, ServerEvent::VoiceAnswer { .. });
        self.gw.expect(answer).await;
    }

    async fn share(&mut self) {
        let track = OutgoingTrack {
            mid: self.mid.clone(),
            kind: TrackKind::Screen,
        };
        self.offer(vec![], vec![track]).await;
    }

    async fn watch(&mut self, user: Option<UserId>) {
        let track = |user_id| VoiceTrack {
            mid: self.mid.clone(),
            user_id,
            kind: TrackKind::Screen,
        };
        self.offer(user.map(track).into_iter().collect(), vec![])
            .await;
    }

    /// The next news about who watches this person.
    async fn viewers(&mut self) -> Vec<UserId> {
        let news = |e: &ServerEvent| matches!(e, ServerEvent::VoiceViewers { .. });
        match self.gw.expect(news).await {
            ServerEvent::VoiceViewers { viewers } => viewers,
            _ => unreachable!(),
        }
    }
}

/// People who share learn who watches them, so they needn't send anything
/// while nobody does.
#[tokio::test]
async fn streamers_know_who_watches() {
    let s = common::start().await;
    let owner = s.owner().await;
    let voice = voice_channel(&s, &owner.token).await;
    let bob = s.member(&owner.token, "bob").await;
    let cat = s.member(&owner.token, "cat").await;
    let mut ana = OnScreen::new(&s, &owner, voice, Direction::SendOnly).await;
    let mut bob = OnScreen::new(&s, &bob, voice, Direction::RecvOnly).await;
    let mut cat = OnScreen::new(&s, &cat, voice, Direction::RecvOnly).await;

    ana.share().await;
    assert_eq!(ana.viewers().await, [0; 0]);
    bob.watch(Some(ana.id)).await;
    assert_eq!(ana.viewers().await, [bob.id]);
    cat.watch(Some(ana.id)).await;
    assert_eq!(ana.viewers().await, [bob.id, cat.id]);
    // The same once more is no news. Then Bob stops watching.
    cat.watch(Some(ana.id)).await;
    bob.watch(None).await;
    assert_eq!(ana.viewers().await, [cat.id]);
    // Cat is gone without a word.
    cat.gw.close().await;
    assert_eq!(ana.viewers().await, [0; 0]);

    // It's nobody else's business.
    let news = |e: &ServerEvent| matches!(e, ServerEvent::VoiceViewers { .. });
    bob.gw.expect_none(Duration::from_millis(200), news).await;

    // Whoever starts sharing with people watching already hears so at once.
    bob.watch(Some(ana.id)).await;
    assert_eq!(ana.viewers().await, [bob.id]);
    ana.gw.send(&join(voice)).await;
    ana.gw.expect(is_state(ana.id)).await;
    ana.share().await;
    assert_eq!(ana.viewers().await, [bob.id], "after joining again");
}

#[tokio::test]
async fn broken_and_silent_connections_are_ended() {
    let s = common::start().await;
    let owner = s.owner().await;
    let voice = voice_channel(&s, &owner.token).await;
    let (mut gw, _) = s.gateway(&owner.token).await;
    let ended = |e: &ServerEvent| matches!(e, ServerEvent::VoiceEnded { .. });

    gw.send(&join(voice)).await;
    let (id, sdp, tracks, sending) = (1, "not sdp".into(), vec![], vec![]);
    gw.send(&ClientEvent::VoiceOffer {
        id,
        sdp,
        tracks,
        sending,
    })
    .await;
    let reason = VoiceEnd::Failed;
    assert_eq!(gw.expect(ended).await, ServerEvent::VoiceEnded { reason });

    // A good offer, but the client's packets never arrive (UDP blocked).
    let mut t = Talker::new(&s, &owner, voice).await;
    t.listen_to(&[]).await;
    let start = Instant::now();
    let event = t.gw.wait_for(Duration::from_secs(20), ended).await;
    let reason = VoiceEnd::NeverConnected;
    assert_eq!(event, ServerEvent::VoiceEnded { reason });
    assert!(start.elapsed() > Duration::from_secs(14));
}
