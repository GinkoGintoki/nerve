//! What sounds like what. No UI, and nothing is played here.

use nerve_proto::{ChannelId, Message, ServerEvent};
use nerve_voice::sounds::Sound;

use crate::state::Chat;
use crate::voice::Switches;

/// For someone in the voice channel `here`. Ask before the event is applied to
/// `chat`: it's about what changes.
pub fn of_event(event: &ServerEvent, chat: &Chat, here: Option<ChannelId>) -> Option<Sound> {
    let here = here?;
    let (user, now) = match event {
        ServerEvent::VoiceState { state } => (state.user_id, Some(state)),
        ServerEvent::VoiceLeft { user_id } => (*user_id, None),
        _ => return None,
    };
    let was = chat.voice_state(user).filter(|s| s.channel_id == here);
    let now = now.filter(|s| s.channel_id == here);
    let me = chat.me_id() == Some(user);
    match (was, now) {
        // Your own coming and going sounds when you click.
        (None, Some(_)) if !me => Some(Sound::SomeoneJoined),
        (Some(_), None) if !me => Some(Sound::SomeoneLeft),
        (Some(was), Some(now)) => match (&was.stream, &now.stream) {
            (None, Some(_)) => Some(Sound::StreamStarted),
            (Some(_), None) => Some(Sound::StreamStopped),
            _ => None,
        },
        _ => None,
    }
}

pub fn of_switches(was: Switches, now: Switches) -> Option<Sound> {
    if was.deafened != now.deafened {
        Some(if now.deafened {
            Sound::Deafened
        } else {
            Sound::Undeafened
        })
    } else if was.muted != now.muted {
        Some(if now.muted {
            Sound::Muted
        } else {
            Sound::Unmuted
        })
    } else {
        None
    }
}

/// Whether a new message deserves a sound. `reading` is the channel in front
/// of the user's eyes, if any.
pub fn announces(message: &Message, chat: &Chat, reading: Option<ChannelId>) -> bool {
    chat.me_id() != Some(message.author_id) && reading != Some(message.channel_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nerve_proto::{Role, StreamInfo, User, VoiceState};

    const ME: i64 = 1;
    const LERA: i64 = 2;
    const HERE: i64 = 10;
    const ELSEWHERE: i64 = 11;

    fn chat() -> Chat {
        let mut chat = Chat::default();
        chat.me = Some(User {
            id: ME,
            username: "me".into(),
            display_name: "me".into(),
            role: Role::Member,
            created_at: 0,
            avatar: None,
            avatar_given: false,
        });
        chat
    }

    fn state(user_id: i64, channel_id: i64, sharing: bool) -> ServerEvent {
        let state = VoiceState {
            user_id,
            channel_id,
            muted: false,
            deafened: false,
            stream: sharing.then(|| StreamInfo {
                title: "Screen 1".into(),
                sound: true,
            }),
        };
        ServerEvent::VoiceState { state }
    }

    /// The sounds of these events, one after the other.
    fn sounds(here: Option<ChannelId>, events: &[ServerEvent]) -> Vec<Option<Sound>> {
        let mut chat = chat();
        let hear = |event: &ServerEvent| {
            let sound = of_event(event, &chat, here);
            chat.apply(event.clone());
            sound
        };
        events.iter().map(hear).collect()
    }

    #[test]
    fn people_and_streams_in_your_channel_are_heard() {
        let left = ServerEvent::VoiceLeft { user_id: LERA };
        let events = [
            state(LERA, HERE, false),
            state(LERA, HERE, false), // muted or so
            state(LERA, HERE, true),
            state(LERA, HERE, false),
            state(LERA, ELSEWHERE, false),
            state(LERA, HERE, true),
            left.clone(),
            left,
        ];
        assert_eq!(
            sounds(Some(HERE), &events),
            [
                Some(Sound::SomeoneJoined),
                None,
                Some(Sound::StreamStarted),
                Some(Sound::StreamStopped),
                Some(Sound::SomeoneLeft),
                Some(Sound::SomeoneJoined),
                Some(Sound::SomeoneLeft),
                None,
            ]
        );
        assert_eq!(sounds(None, &events), [None; 8], "not in voice");
        let others = [state(LERA, ELSEWHERE, false), state(LERA, ELSEWHERE, true)];
        assert_eq!(sounds(Some(HERE), &others), [None; 2], "another channel");
    }

    #[test]
    fn of_your_own_only_the_stream_is_heard_from_the_server() {
        let events = [
            state(ME, HERE, false),
            state(ME, HERE, true),
            state(ME, HERE, false),
            ServerEvent::VoiceLeft { user_id: ME },
        ];
        assert_eq!(
            sounds(Some(HERE), &events),
            [
                None,
                Some(Sound::StreamStarted),
                Some(Sound::StreamStopped),
                None
            ]
        );
    }

    #[test]
    fn switches_sound_like_what_changed() {
        let mut switches = Switches::default();
        let mut hear = |change: fn(&mut Switches)| {
            let was = switches;
            change(&mut switches);
            of_switches(was, switches)
        };
        assert_eq!(hear(Switches::toggle_mute), Some(Sound::Muted));
        assert_eq!(hear(Switches::toggle_deafen), Some(Sound::Deafened));
        // Brings back the sound, too.
        assert_eq!(hear(Switches::toggle_mute), Some(Sound::Undeafened));
        assert_eq!(hear(Switches::toggle_mute), Some(Sound::Muted));
        assert_eq!(hear(Switches::toggle_mute), Some(Sound::Unmuted));
        assert_eq!(hear(|_| ()), None);
    }
}
