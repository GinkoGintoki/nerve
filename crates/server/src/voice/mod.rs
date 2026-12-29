//! Voice channels: who is in which one (this file) and the packet relay that
//! carries their sound (`relay`).
//!
//! A person is in at most one voice channel, from one connection. Each join is
//! a new *session*; everything the relay does refers to session numbers, so
//! late news about an old session can never affect a newer one.

mod relay;
mod sockets;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};

use nerve_proto::{
    ChannelId, OutgoingTrack, ServerEvent, StreamInfo, UserId, VoiceEnd, VoiceState, VoiceTrack,
};
use tokio::sync::mpsc;

use crate::hub::{Audience, Hub};

pub type SessionId = u64;

/// Events for one gateway connection only, such as [`ServerEvent::VoiceAnswer`].
pub type Direct = mpsc::UnboundedSender<ServerEvent>;

pub struct Voice {
    hub: Arc<Hub>,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    members: BTreeMap<UserId, Member>,
    last_session: SessionId,
    relay: Option<mpsc::UnboundedSender<relay::Command>>,
}

struct Member {
    session: SessionId,
    state: VoiceState,
    speaking: bool,
    direct: Direct,
}

impl Inner {
    fn to_relay(&self, command: relay::Command) -> bool {
        self.relay.as_ref().is_some_and(|r| r.send(command).is_ok())
    }

    fn member(&mut self, user: UserId, session: SessionId) -> Option<&mut Member> {
        self.members.get_mut(&user).filter(|m| m.session == session)
    }
}

impl Voice {
    pub fn new(hub: Arc<Hub>) -> Self {
        Self {
            hub,
            inner: Mutex::default(),
        }
    }

    /// Start relaying on `listen`'s UDP port; for 0.0.0.0 or [::], on each of
    /// this computer's addresses. Stops when this `Voice` is dropped.
    pub fn start(self: &Arc<Self>, listen: SocketAddr) -> std::io::Result<()> {
        let (tx, rx) = mpsc::unbounded_channel();
        let relay = relay::Relay::new(listen, Arc::downgrade(self))?;
        tokio::spawn(relay.run(rx));
        self.lock().relay = Some(tx);
        Ok(())
    }

    // Events are published while the lock is held, so everyone sees changes
    // in the order they happened.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn publish_state(&self, state: VoiceState) {
        self.hub
            .publish(&ServerEvent::VoiceState { state }, Audience::All);
    }

    fn publish_speaking(&self, user_id: UserId, speaking: bool) {
        self.hub.publish(
            &ServerEvent::VoiceSpeaking { user_id, speaking },
            Audience::All,
        );
    }

    /// Everyone currently in a voice channel.
    pub fn states(&self) -> Vec<VoiceState> {
        self.lock()
            .members
            .values()
            .map(|m| m.state.clone())
            .collect()
    }

    /// Enter a channel, ending any session this person had before.
    pub fn join(&self, state: VoiceState, direct: Direct) -> SessionId {
        let mut inner = self.lock();
        inner.last_session += 1;
        let session = inner.last_session;
        let member = Member {
            session,
            state: state.clone(),
            speaking: false,
            direct: direct.clone(),
        };
        if let Some(old) = inner.members.insert(state.user_id, member) {
            inner.to_relay(relay::Command::Remove(old.session));
            if !old.direct.same_channel(&direct) {
                let _ = old.direct.send(ServerEvent::VoiceEnded {
                    reason: VoiceEnd::JoinedElsewhere,
                });
            }
        }
        self.publish_state(state);
        session
    }

    pub fn offer(
        &self,
        user: UserId,
        session: SessionId,
        id: u32,
        sdp: String,
        tracks: Vec<VoiceTrack>,
        sending: Vec<OutgoingTrack>,
    ) {
        let mut inner = self.lock();
        let Some(member) = inner.member(user, session) else {
            return;
        };
        let command = relay::Command::Offer {
            session,
            user,
            channel: member.state.channel_id,
            id,
            sdp,
            tracks,
            sending,
            direct: member.direct.clone(),
        };
        if !inner.to_relay(command) {
            self.remove(&mut inner, user, session, Some(VoiceEnd::Failed));
        }
    }

    pub fn update(&self, user: UserId, session: SessionId, muted: bool, deafened: bool) {
        let mut inner = self.lock();
        let Some(member) = inner.member(user, session) else {
            return;
        };
        if (member.state.muted, member.state.deafened) == (muted, deafened) {
            return;
        }
        member.state.muted = muted;
        member.state.deafened = deafened;
        let stopped_speaking = (muted || deafened) && std::mem::take(&mut member.speaking);
        self.publish_state(member.state.clone());
        if stopped_speaking {
            self.publish_speaking(user, false);
        }
    }

    pub fn speaking(&self, user: UserId, session: SessionId, speaking: bool) {
        let mut inner = self.lock();
        let Some(member) = inner.member(user, session) else {
            return;
        };
        let speaking = speaking && !member.state.muted && !member.state.deafened;
        if member.speaking != speaking {
            member.speaking = speaking;
            self.publish_speaking(user, speaking);
        }
    }

    /// Start, change or stop (`None`) sharing a screen.
    pub fn stream(&self, user: UserId, session: SessionId, stream: Option<StreamInfo>) {
        let mut inner = self.lock();
        let Some(member) = inner.member(user, session) else {
            return;
        };
        if member.state.stream != stream {
            member.state.stream = stream;
            self.publish_state(member.state.clone());
        }
    }

    /// Somebody in some channel shares a screen: the connection is busy.
    pub fn somebody_shares(&self) -> bool {
        let inner = self.lock();
        inner.members.values().any(|m| m.state.stream.is_some())
    }

    pub fn leave(&self, user: UserId, session: SessionId) {
        self.remove(&mut self.lock(), user, session, None);
    }

    /// A channel was deleted: everybody in it is out.
    pub fn channel_deleted(&self, channel: ChannelId) {
        let mut inner = self.lock();
        let gone: Vec<_> = inner
            .members
            .values()
            .filter(|m| m.state.channel_id == channel)
            .map(|m| (m.state.user_id, m.session))
            .collect();
        for (user, session) in gone {
            self.remove(&mut inner, user, session, Some(VoiceEnd::NoSuchChannel));
        }
    }

    /// The relay lost or rejected a session.
    fn ended(&self, user: UserId, session: SessionId, reason: VoiceEnd) {
        tracing::info!(user, session, ?reason, "voice session ended");
        self.remove(&mut self.lock(), user, session, Some(reason));
    }

    fn remove(&self, inner: &mut Inner, user: UserId, session: SessionId, tell: Option<VoiceEnd>) {
        if inner.member(user, session).is_none() {
            return;
        }
        let member = inner.members.remove(&user).expect("just found");
        inner.to_relay(relay::Command::Remove(session));
        if let Some(reason) = tell {
            let _ = member.direct.send(ServerEvent::VoiceEnded { reason });
        }
        self.hub
            .publish(&ServerEvent::VoiceLeft { user_id: user }, Audience::All);
    }
}
