//! Everything the app knows about the server, kept up to date by applying
//! gateway events. No UI and no I/O, so it's tested in isolation.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use nerve_proto::{
    Channel, ChannelId, ChannelKind, Message, MessageId, ServerEvent, User, UserId, VoiceState,
};

/// How long "… is typing" stays up without a refresh (the server's hint).
pub const TYPING_SHOWS_FOR: Duration = Duration::from_secs(8);

/// A message we sent that the server hasn't confirmed yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub nonce: String,
    pub content: String,
    /// Set when sending failed; the text explains why.
    pub error: Option<String>,
}

/// One channel's loaded history: a contiguous run of the newest messages.
#[derive(Debug, Default, Clone)]
pub struct ChannelLog {
    /// Sorted by id (= time order).
    pub messages: Vec<Message>,
    pub pending: Vec<Pending>,
    /// The latest page has been fetched; live events keep it current.
    pub loaded: bool,
    /// There may be older messages on the server.
    pub has_older: bool,
}

/// What changed, so the UI only redoes what it must.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Fresh snapshot: redraw everything.
    Everything,
    Channels,
    Members,
    Messages(ChannelId),
    Typing(ChannelId),
    /// Who is in voice, muted or speaking.
    Voice,
    Nothing,
}

/// Someone in a voice channel, as the sidebar shows them.
#[derive(Debug, Clone, PartialEq)]
pub struct InVoice<'a> {
    pub user: &'a User,
    pub state: VoiceState,
    pub speaking: bool,
}

#[derive(Debug, Default)]
pub struct Chat {
    pub me: Option<User>,
    users: HashMap<UserId, User>,
    channels: Vec<Channel>,
    online: HashSet<UserId>,
    logs: HashMap<ChannelId, ChannelLog>,
    typing: HashMap<ChannelId, HashMap<UserId, Instant>>,
    voice: BTreeMap<UserId, VoiceState>,
    speaking: HashSet<UserId>,
}

impl Chat {
    pub fn me_id(&self) -> Option<UserId> {
        self.me.as_ref().map(|u| u.id)
    }

    pub fn user(&self, id: UserId) -> Option<&User> {
        self.users.get(&id)
    }

    /// Everyone on the server, in no order.
    pub fn users(&self) -> impl Iterator<Item = &User> {
        self.users.values()
    }

    /// Channels in display order.
    pub fn channels(&self) -> &[Channel] {
        &self.channels
    }

    pub fn channel(&self, id: ChannelId) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }

    pub fn first_text_channel(&self) -> Option<ChannelId> {
        self.channels
            .iter()
            .find(|c| c.kind == ChannelKind::Text)
            .map(|c| c.id)
    }

    pub fn is_online(&self, id: UserId) -> bool {
        self.online.contains(&id)
    }

    /// Members split into (online, offline), each sorted by name.
    pub fn members(&self) -> (Vec<&User>, Vec<&User>) {
        let mut users: Vec<&User> = self.users.values().collect();
        users.sort_by_key(|u| (u.display_name.to_lowercase(), u.id));
        users.into_iter().partition(|u| self.online.contains(&u.id))
    }

    /// Where and how someone is in voice.
    pub fn voice_state(&self, user: UserId) -> Option<&VoiceState> {
        self.voice.get(&user)
    }

    /// Everyone in a voice channel, sorted by name.
    pub fn in_voice(&self, channel: ChannelId) -> Vec<InVoice<'_>> {
        let mut people: Vec<_> = self
            .voice
            .values()
            .filter(|state| state.channel_id == channel)
            .filter_map(|state| {
                Some(InVoice {
                    user: self.users.get(&state.user_id)?,
                    state: state.clone(),
                    speaking: self.speaking.contains(&state.user_id),
                })
            })
            .collect();
        people.sort_by_key(|p| (p.user.display_name.to_lowercase(), p.user.id));
        people
    }

    /// The people I'd hear in a voice channel.
    pub fn others_in_voice(&self, channel: ChannelId) -> Vec<UserId> {
        let me = self.me_id();
        self.voice
            .values()
            .filter(|s| s.channel_id == channel && Some(s.user_id) != me)
            .map(|s| s.user_id)
            .collect()
    }

    pub fn log(&self, channel: ChannelId) -> Option<&ChannelLog> {
        self.logs.get(&channel)
    }

    /// People typing in `channel` right now, excluding me.
    pub fn typing_in(&self, channel: ChannelId, now: Instant) -> Vec<&User> {
        let me = self.me_id();
        let mut names: Vec<&User> = self
            .typing
            .get(&channel)
            .into_iter()
            .flatten()
            .filter(|(id, since)| {
                Some(**id) != me && now.duration_since(**since) < TYPING_SHOWS_FOR
            })
            .filter_map(|(id, _)| self.users.get(id))
            .collect();
        names.sort_by_key(|u| u.display_name.to_lowercase());
        names
    }

    pub fn apply(&mut self, event: ServerEvent) -> Change {
        self.apply_at(event, Instant::now())
    }

    pub fn apply_at(&mut self, event: ServerEvent, now: Instant) -> Change {
        match event {
            ServerEvent::Ready {
                user,
                users,
                channels,
                online,
                voice,
            } => {
                self.me = Some(user);
                self.users = users.into_iter().map(|u| (u.id, u)).collect();
                self.channels = channels;
                self.sort_channels();
                self.online = online.into_iter().collect();
                self.typing.clear();
                self.voice = voice.into_iter().map(|s| (s.user_id, s)).collect();
                self.speaking.clear();
                // We may have missed messages while disconnected; history is
                // fetched again when a channel is shown. Unsent messages stay.
                for log in self.logs.values_mut() {
                    log.messages.clear();
                    log.loaded = false;
                    log.has_older = false;
                }
                self.logs.retain(|_, log| !log.pending.is_empty());
                Change::Everything
            }
            ServerEvent::MessageCreated { message, nonce } => {
                let channel = message.channel_id;
                self.stop_typing(channel, message.author_id);
                let log = self.logs.entry(channel).or_default();
                if let Some(nonce) = nonce {
                    log.pending.retain(|p| p.nonce != nonce);
                }
                // Only keep it if this channel's latest history is loaded;
                // otherwise it arrives with the next fetch.
                if log.loaded {
                    insert_sorted(&mut log.messages, message);
                }
                Change::Messages(channel)
            }
            ServerEvent::MessageUpdated { message } => {
                let channel = message.channel_id;
                if let Some(log) = self.logs.get_mut(&channel)
                    && let Some(slot) = log.messages.iter_mut().find(|m| m.id == message.id)
                {
                    *slot = message;
                    return Change::Messages(channel);
                }
                Change::Nothing
            }
            ServerEvent::MessageDeleted {
                channel_id,
                message_id,
            } => {
                if let Some(log) = self.logs.get_mut(&channel_id) {
                    let before = log.messages.len();
                    log.messages.retain(|m| m.id != message_id);
                    if log.messages.len() != before {
                        return Change::Messages(channel_id);
                    }
                }
                Change::Nothing
            }
            ServerEvent::ChannelCreated { channel } | ServerEvent::ChannelUpdated { channel } => {
                match self.channels.iter_mut().find(|c| c.id == channel.id) {
                    Some(slot) => *slot = channel,
                    None => self.channels.push(channel),
                }
                self.sort_channels();
                Change::Channels
            }
            ServerEvent::ChannelDeleted { channel_id } => {
                self.channels.retain(|c| c.id != channel_id);
                self.logs.remove(&channel_id);
                self.typing.remove(&channel_id);
                Change::Channels
            }
            ServerEvent::UserJoined { user } | ServerEvent::UserUpdated { user } => {
                if self.me.as_ref().is_some_and(|me| me.id == user.id) {
                    self.me = Some(user.clone());
                }
                self.users.insert(user.id, user);
                Change::Members
            }
            ServerEvent::Presence { user_id, online } => {
                if online {
                    self.online.insert(user_id);
                } else {
                    self.online.remove(&user_id);
                    for typers in self.typing.values_mut() {
                        typers.remove(&user_id);
                    }
                }
                Change::Members
            }
            ServerEvent::Typing {
                channel_id,
                user_id,
            } => {
                self.typing
                    .entry(channel_id)
                    .or_default()
                    .insert(user_id, now);
                Change::Typing(channel_id)
            }
            ServerEvent::VoiceState { state } => {
                self.voice.insert(state.user_id, state);
                Change::Voice
            }
            ServerEvent::VoiceLeft { user_id } => {
                self.voice.remove(&user_id);
                self.speaking.remove(&user_id);
                Change::Voice
            }
            ServerEvent::VoiceSpeaking { user_id, speaking } => {
                if speaking {
                    self.speaking.insert(user_id);
                } else {
                    self.speaking.remove(&user_id);
                }
                Change::Voice
            }
            // About this connection's own call; see `voice::Call`.
            ServerEvent::VoiceAnswer { .. }
            | ServerEvent::VoiceViewers { .. }
            | ServerEvent::VoiceEnded { .. } => Change::Nothing,
            // See `updater`.
            ServerEvent::AppReleased { .. } => Change::Nothing,
        }
    }

    fn stop_typing(&mut self, channel: ChannelId, user: UserId) {
        if let Some(typers) = self.typing.get_mut(&channel) {
            typers.remove(&user);
        }
    }

    fn sort_channels(&mut self) {
        self.channels.sort_by_key(|c| (c.position, c.id));
    }

    /// The newest page of a channel arrived (oldest first, as the server sends it).
    pub fn latest_loaded(&mut self, channel: ChannelId, page: Vec<Message>, page_size: usize) {
        let log = self.logs.entry(channel).or_default();
        log.has_older = page.len() >= page_size;
        // Keep anything that arrived live while the page was in flight.
        let live = std::mem::take(&mut log.messages);
        log.messages = page;
        for message in live {
            insert_sorted(&mut log.messages, message);
        }
        log.loaded = true;
    }

    /// An older page arrived for "load more" (oldest first).
    pub fn older_loaded(&mut self, channel: ChannelId, page: Vec<Message>, page_size: usize) {
        let log = self.logs.entry(channel).or_default();
        log.has_older = page.len() >= page_size;
        for message in page {
            insert_sorted(&mut log.messages, message);
        }
    }

    /// Show a message as "sending…" until the server confirms it.
    pub fn add_pending(&mut self, channel: ChannelId, nonce: String, content: String) {
        self.logs.entry(channel).or_default().pending.push(Pending {
            nonce,
            content,
            error: None,
        });
    }

    /// The send request returned. On success the message may already be in
    /// place from the live event; either way it ends up there exactly once.
    pub fn send_finished(
        &mut self,
        channel: ChannelId,
        nonce: &str,
        result: Result<Message, String>,
    ) {
        let log = self.logs.entry(channel).or_default();
        match result {
            Ok(message) => {
                log.pending.retain(|p| p.nonce != nonce);
                if log.loaded {
                    insert_sorted(&mut log.messages, message);
                }
            }
            Err(error) => {
                if let Some(p) = log.pending.iter_mut().find(|p| p.nonce == nonce) {
                    p.error = Some(error);
                }
            }
        }
    }

    /// It's on its way once more.
    pub fn retry_pending(&mut self, channel: ChannelId, nonce: &str) {
        if let Some(log) = self.logs.get_mut(&channel)
            && let Some(pending) = log.pending.iter_mut().find(|p| p.nonce == nonce)
        {
            pending.error = None;
        }
    }

    pub fn dismiss_pending(&mut self, channel: ChannelId, nonce: &str) {
        if let Some(log) = self.logs.get_mut(&channel) {
            log.pending.retain(|p| p.nonce != nonce);
        }
    }

    pub fn oldest_loaded(&self, channel: ChannelId) -> Option<MessageId> {
        self.logs.get(&channel)?.messages.first().map(|m| m.id)
    }
}

/// Insert keeping id order; an existing message with the same id is replaced.
fn insert_sorted(messages: &mut Vec<Message>, message: Message) {
    match messages.binary_search_by_key(&message.id, |m| m.id) {
        Ok(i) => messages[i] = message,
        Err(i) => messages.insert(i, message),
    }
}

/// Whether `message` continues the previous one visually (same author,
/// within 5 minutes), so its name and avatar can be left out.
pub fn continues(previous: Option<&Message>, message: &Message) -> bool {
    previous.is_some_and(|p| {
        p.author_id == message.author_id && message.created_at - p.created_at < 5 * 60 * 1000
    })
}

/// The smallest edit turning list `old` into `new`: replace `old[range]`
/// with `count` new items. Lets the UI keep its scroll position and measured
/// row heights for everything that didn't change.
pub fn splice_between<T: PartialEq>(
    old: &[T],
    new: &[T],
) -> Option<(std::ops::Range<usize>, usize)> {
    if old == new {
        return None;
    }
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    Some((prefix..old.len() - suffix, new.len() - prefix - suffix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nerve_proto::Role;

    fn user(id: UserId, name: &str) -> User {
        User {
            id,
            username: name.to_lowercase(),
            display_name: name.into(),
            role: Role::Member,
            created_at: 0,
            avatar: None,
            avatar_given: false,
        }
    }

    fn channel(id: ChannelId, name: &str, kind: ChannelKind, position: i64) -> Channel {
        Channel {
            id,
            name: name.into(),
            kind,
            position,
        }
    }

    fn msg(id: MessageId, channel: ChannelId, author: UserId, at: i64) -> Message {
        Message {
            id,
            channel_id: channel,
            author_id: author,
            content: format!("message {id}"),
            reply_to: None,
            created_at: at,
            edited_at: None,
            pictures: Vec::new(),
        }
    }

    fn ready() -> Chat {
        let mut chat = Chat::default();
        let change = chat.apply(ServerEvent::Ready {
            user: user(1, "Ana"),
            users: vec![user(1, "Ana"), user(2, "bob"), user(3, "Cem")],
            channels: vec![
                channel(11, "General", ChannelKind::Voice, 1),
                channel(10, "general", ChannelKind::Text, 0),
            ],
            online: vec![1, 2],
            voice: vec![],
        });
        assert_eq!(change, Change::Everything);
        chat
    }

    #[test]
    fn ready_fills_everything_in_display_order() {
        let chat = ready();
        assert_eq!(chat.me_id(), Some(1));
        let names: Vec<_> = chat.channels().iter().map(|c| c.id).collect();
        assert_eq!(names, [10, 11]);
        assert_eq!(chat.first_text_channel(), Some(10));
        let (online, offline) = chat.members();
        assert_eq!(online.iter().map(|u| u.id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(offline.iter().map(|u| u.id).collect::<Vec<_>>(), [3]);
    }

    #[test]
    fn live_messages_only_join_a_loaded_channel() {
        let mut chat = ready();
        chat.apply(ServerEvent::MessageCreated {
            message: msg(5, 10, 2, 0),
            nonce: None,
        });
        assert!(chat.log(10).unwrap().messages.is_empty(), "not loaded yet");

        chat.latest_loaded(10, vec![msg(3, 10, 2, 0), msg(5, 10, 2, 0)], 50);
        chat.apply(ServerEvent::MessageCreated {
            message: msg(7, 10, 3, 0),
            nonce: None,
        });
        let ids: Vec<_> = chat
            .log(10)
            .unwrap()
            .messages
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, [3, 5, 7]);
        assert!(
            !chat.log(10).unwrap().has_older,
            "short page means no older"
        );
    }

    #[test]
    fn messages_arriving_during_a_fetch_are_kept() {
        let mut chat = ready();
        chat.latest_loaded(10, vec![], 50);
        chat.apply(ServerEvent::MessageCreated {
            message: msg(9, 10, 2, 0),
            nonce: None,
        });
        // A refetch returns older state that doesn't include 9 yet.
        chat.latest_loaded(10, vec![msg(8, 10, 2, 0)], 50);
        let ids: Vec<_> = chat
            .log(10)
            .unwrap()
            .messages
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, [8, 9]);
    }

    #[test]
    fn own_message_appears_once_whichever_arrives_first() {
        for echo_first in [true, false] {
            let mut chat = ready();
            chat.latest_loaded(10, vec![], 50);
            chat.add_pending(10, "n1".into(), "hi".into());
            assert_eq!(chat.log(10).unwrap().pending.len(), 1);
            let echo = ServerEvent::MessageCreated {
                message: msg(20, 10, 1, 0),
                nonce: Some("n1".into()),
            };
            if echo_first {
                chat.apply(echo.clone());
                chat.send_finished(10, "n1", Ok(msg(20, 10, 1, 0)));
            } else {
                chat.send_finished(10, "n1", Ok(msg(20, 10, 1, 0)));
                chat.apply(echo);
            }
            let log = chat.log(10).unwrap();
            assert!(log.pending.is_empty());
            assert_eq!(log.messages.len(), 1, "echo_first={echo_first}");
        }
    }

    #[test]
    fn failed_send_stays_visible_until_dismissed() {
        let mut chat = ready();
        chat.add_pending(10, "n1".into(), "hi".into());
        chat.send_finished(10, "n1", Err("message is too long".into()));
        let pending = &chat.log(10).unwrap().pending;
        assert_eq!(pending[0].error.as_deref(), Some("message is too long"));
        chat.dismiss_pending(10, "n1");
        assert!(chat.log(10).unwrap().pending.is_empty());
    }

    #[test]
    fn older_pages_prepend_and_report_the_end() {
        let mut chat = ready();
        let page: Vec<_> = (51..=100).map(|id| msg(id, 10, 2, 0)).collect();
        chat.latest_loaded(10, page, 50);
        assert!(chat.log(10).unwrap().has_older);
        assert_eq!(chat.oldest_loaded(10), Some(51));
        chat.older_loaded(10, (40..=50).map(|id| msg(id, 10, 2, 0)).collect(), 50);
        let log = chat.log(10).unwrap();
        assert_eq!(log.messages.first().unwrap().id, 40);
        assert_eq!(log.messages.len(), 61);
        assert!(!log.has_older);
    }

    #[test]
    fn edits_and_deletes_apply_in_place() {
        let mut chat = ready();
        chat.latest_loaded(10, vec![msg(1, 10, 2, 0), msg(2, 10, 2, 0)], 50);
        let mut edited = msg(1, 10, 2, 0);
        edited.content = "fixed".into();
        edited.edited_at = Some(5);
        assert_eq!(
            chat.apply(ServerEvent::MessageUpdated { message: edited }),
            Change::Messages(10)
        );
        assert_eq!(chat.log(10).unwrap().messages[0].content, "fixed");
        assert_eq!(
            chat.apply(ServerEvent::MessageDeleted {
                channel_id: 10,
                message_id: 2
            }),
            Change::Messages(10)
        );
        assert_eq!(chat.log(10).unwrap().messages.len(), 1);
        assert_eq!(
            chat.apply(ServerEvent::MessageDeleted {
                channel_id: 10,
                message_id: 99
            }),
            Change::Nothing
        );
    }

    #[test]
    fn reconnect_snapshot_drops_stale_history_but_keeps_unsent() {
        let mut chat = ready();
        chat.latest_loaded(10, vec![msg(1, 10, 2, 0)], 50);
        chat.add_pending(10, "n1".into(), "hi".into());
        chat.apply(ServerEvent::Ready {
            user: user(1, "Ana"),
            users: vec![user(1, "Ana")],
            channels: vec![channel(10, "general", ChannelKind::Text, 0)],
            online: vec![1],
            voice: vec![],
        });
        let log = chat.log(10).unwrap();
        assert!(!log.loaded && log.messages.is_empty());
        assert_eq!(log.pending.len(), 1);
    }

    #[test]
    fn typing_expires_ignores_me_and_stops_on_message() {
        let mut chat = ready();
        let t0 = Instant::now();
        for user_id in [1, 2] {
            chat.apply_at(
                ServerEvent::Typing {
                    channel_id: 10,
                    user_id,
                },
                t0,
            );
        }
        let names = |chat: &Chat, at| -> Vec<UserId> {
            chat.typing_in(10, at).iter().map(|u| u.id).collect()
        };
        assert_eq!(names(&chat, t0), [2], "my own typing isn't shown");
        assert!(names(&chat, t0 + TYPING_SHOWS_FOR).is_empty(), "expires");
        chat.apply_at(
            ServerEvent::MessageCreated {
                message: msg(1, 10, 2, 0),
                nonce: None,
            },
            t0,
        );
        assert!(
            names(&chat, t0).is_empty(),
            "sending a message stops typing"
        );
    }

    #[test]
    fn presence_and_new_users_update_members() {
        let mut chat = ready();
        chat.apply(ServerEvent::UserJoined {
            user: user(4, "Dina"),
        });
        chat.apply(ServerEvent::Presence {
            user_id: 4,
            online: true,
        });
        chat.apply(ServerEvent::Presence {
            user_id: 2,
            online: false,
        });
        let (online, offline) = chat.members();
        assert_eq!(online.iter().map(|u| u.id).collect::<Vec<_>>(), [1, 4]);
        assert_eq!(offline.iter().map(|u| u.id).collect::<Vec<_>>(), [2, 3]);
    }

    #[test]
    fn channel_events_keep_order() {
        let mut chat = ready();
        chat.apply(ServerEvent::ChannelCreated {
            channel: channel(12, "memes", ChannelKind::Text, 2),
        });
        chat.apply(ServerEvent::ChannelUpdated {
            channel: channel(12, "memes", ChannelKind::Text, -1),
        });
        let ids: Vec<_> = chat.channels().iter().map(|c| c.id).collect();
        assert_eq!(ids, [12, 10, 11]);
        chat.apply(ServerEvent::ChannelDeleted { channel_id: 12 });
        assert_eq!(chat.channels().len(), 2);
    }

    #[test]
    fn grouping_needs_same_author_within_five_minutes() {
        let a = msg(1, 10, 2, 0);
        assert!(!continues(None, &a));
        assert!(continues(Some(&a), &msg(2, 10, 2, 299_999)));
        assert!(!continues(Some(&a), &msg(2, 10, 2, 300_000)));
        assert!(!continues(Some(&a), &msg(2, 10, 3, 1)));
    }

    #[test]
    fn splice_finds_the_changed_middle() {
        assert_eq!(splice_between(&[1, 2, 3], &[1, 2, 3]), None);
        assert_eq!(
            splice_between(&[1, 2, 3], &[1, 2, 3, 4]),
            Some((3..3, 1)),
            "append"
        );
        assert_eq!(
            splice_between(&[3, 4], &[1, 2, 3, 4]),
            Some((0..0, 2)),
            "prepend"
        );
        assert_eq!(
            splice_between(&[1, 2, 3], &[1, 3]),
            Some((1..2, 0)),
            "delete"
        );
        assert_eq!(splice_between(&[1, 2], &[]), Some((0..2, 0)), "clear");
        assert_eq!(splice_between(&[1, 1], &[1, 1, 1]), Some((2..2, 1)));
    }
}
