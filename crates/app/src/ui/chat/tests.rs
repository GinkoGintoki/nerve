//! What the window shows, checked in GPUI's simulated window: nothing
//! appears on the screen, and nothing is sent or recorded.

mod pictures;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::LazyLock;

use gpui::{
    Bounds, Entity, Modifiers, MouseButton, Pixels, TestAppContext, VisualTestContext, px, size,
};
use gpui_component::Root;
use nerve_app::client::{Api, GatewayUpdate};
use nerve_app::config::{self, SavedSession};
use nerve_app::updater::Update;
use nerve_proto::{Channel, ChannelKind, Message, Role, ServerEvent, StreamInfo, User, VoiceState};
use nerve_update::Version;
use nerve_voice::sounds::Sound;
use nerve_voice::stream::{Arriving, Mirror, Quality};

use super::super::{Globals, art, frame};
use super::channels::Named;
use super::stream::SharePanel;
use super::{ChatEvent, ChatView, Panel, sidebar};

const ME: i64 = 1;
const STELLA: i64 = 2;
const TEXT: i64 = 1;
const VOICE: i64 = 2;

fn user(id: i64, name: &str) -> User {
    User {
        id,
        username: name.into(),
        display_name: name.into(),
        role: Role::Member,
        created_at: 0,
        avatar: None,
        avatar_given: false,
    }
}

fn channel(id: i64, name: &str, kind: ChannelKind) -> Channel {
    Channel {
        id,
        name: name.into(),
        kind,
        position: id,
    }
}

/// A friend with this id, for channels with many people.
fn friend(id: i64) -> User {
    user(id, &format!("friend {id:02}"))
}

fn in_voice(user_id: i64, stream: Option<&str>) -> VoiceState {
    VoiceState {
        user_id,
        channel_id: VOICE,
        muted: false,
        deafened: false,
        stream: stream.map(|title| StreamInfo {
            title: title.into(),
            sound: true,
        }),
    }
}

fn hi(author_id: i64, channel_id: i64) -> ServerEvent {
    let message = Message {
        id: 1,
        channel_id,
        author_id,
        content: "hi".into(),
        reply_to: None,
        created_at: 0,
        edited_at: None,
        pictures: Vec::new(),
    };
    let nonce = None;
    ServerEvent::MessageCreated { message, nonce }
}

/// The main screen, in a voice channel with stella, who shares her screen.
struct Window {
    view: Entity<ChatView>,
    config: tempfile::TempDir,
    /// Sounds that would have been played.
    sounds: Rc<RefCell<Vec<Sound>>>,
}

impl Window {
    /// Just started with a remembered sign-in; the server hasn't answered.
    fn start(user: Option<User>, cx: &mut TestAppContext) -> (Self, &mut VisualTestContext) {
        // Nothing listens there.
        Self::start_with("http://127.0.0.1:9", user, cx)
    }

    fn start_with<'a>(
        server: &str,
        user: Option<User>,
        cx: &'a mut TestAppContext,
    ) -> (Self, &'a mut VisualTestContext) {
        // One for all tests and never stopped: Windows takes seconds to find out
        // that nothing listens (below), longer than a test runs.
        static RUNTIME: LazyLock<tokio::runtime::Runtime> =
            LazyLock::new(|| tokio::runtime::Runtime::new().unwrap());
        let config = tempfile::tempdir().unwrap();
        let remembered = SavedSession {
            server: server.into(),
            username: "me".into(),
            token: Some("secret".into()),
            identity: None,
        };
        config::save(config.path(), &remembered).unwrap();
        cx.update(|cx| {
            gpui_component::init(cx);
            super::super::bind_keys(cx);
            cx.set_global(Globals {
                runtime: RUNTIME.handle().clone(),
                config_dir: config.path().to_owned(),
                updater: None,
            });
        });
        // The window stays offline, with the state below.
        let api = Api::new(&remembered.server).unwrap();
        let mut view = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let chat = gpui::AppContext::new(cx, |cx| ChatView::new(api, user, window, cx));
            view = Some(chat.clone());
            Root::new(chat, window, cx)
        });
        // In front of the user, unlike test windows usually.
        cx.update(|window, _| window.activate_window());
        // As big as the app opens.
        cx.simulate_resize(size(px(1180.), px(760.)));
        let window = Self {
            view: view.unwrap(),
            config,
            sounds: Rc::default(),
        };
        let sounds = window.sounds.clone();
        window.update(cx, |view, _| {
            view.voice.play_alone = Rc::new(move |sound| sounds.borrow_mut().push(sound));
        });
        (window, cx)
    }

    fn open(cx: &mut TestAppContext) -> (Self, &mut VisualTestContext) {
        let (window, cx) = Self::start(Some(user(ME, "me")), cx);
        window.sign_in(cx);
        (window, cx)
    }

    fn sign_in(&self, cx: &mut VisualTestContext) {
        self.update(cx, |view, cx| {
            let ready = ServerEvent::Ready {
                user: user(ME, "me"),
                users: vec![user(ME, "me"), user(STELLA, "stella")],
                channels: vec![
                    channel(TEXT, "general", ChannelKind::Text),
                    channel(VOICE, "General", ChannelKind::Voice),
                ],
                online: vec![ME, STELLA],
                voice: vec![in_voice(ME, None), in_voice(STELLA, Some("Screen 1"))],
            };
            view.voice.pretend_in(VOICE);
            view.apply_event(ready, cx);
            view.select(TEXT, cx);
        });
    }

    fn update(
        &self,
        cx: &mut VisualTestContext,
        f: impl FnOnce(&mut ChatView, &mut gpui::Context<ChatView>),
    ) {
        self.view.update(cx, |view, cx| {
            f(view, cx);
            cx.notify();
        });
        cx.run_until_parked();
    }

    /// The sounds since the last time.
    fn heard(&self) -> Vec<Sound> {
        self.sounds.take()
    }

    fn event(&self, cx: &mut VisualTestContext, event: ServerEvent) {
        self.update(cx, |view, cx| {
            view.apply_event(event, cx);
        });
    }

    /// Someone writes in a channel, long after the message before.
    fn message(&self, cx: &mut VisualTestContext, author_id: i64, channel_id: i64) {
        self.update(cx, |view, _| view.voice.forget_message_sound());
        self.event(cx, hi(author_id, channel_id));
    }

    /// This many people in the channel, with you and stella.
    fn fill_channel(&self, cx: &mut VisualTestContext, people: i64) {
        self.update(cx, |view, cx| {
            for id in 3..=people {
                view.apply_event(ServerEvent::UserJoined { user: friend(id) }, cx);
                let state = in_voice(id, None);
                view.apply_event(ServerEvent::VoiceState { state }, cx);
            }
        });
    }

    fn shares(&self, cx: &mut VisualTestContext, user_id: i64, title: Option<&str>) {
        let state = in_voice(user_id, title);
        self.event(cx, ServerEvent::VoiceState { state });
    }

    /// You may change the channels.
    fn become_admin(&self, cx: &mut VisualTestContext) {
        let mut me = user(ME, "me");
        me.role = Role::Admin;
        self.event(cx, ServerEvent::UserUpdated { user: me });
    }

    /// You share something, as far as the window knows.
    fn share(&self, cx: &mut VisualTestContext, title: &str) -> Mirror {
        let mirror = Mirror::default();
        self.update(cx, |view, cx| {
            view.voice.pretended_share = in_voice(ME, Some(title)).stream;
            view.show_own(mirror.clone(), false, cx);
        });
        self.shares(cx, ME, Some(title));
        mirror
    }

    fn watch_stella(&self, cx: &mut VisualTestContext) {
        self.update(cx, |view, cx| {
            view.open_stream(STELLA, tokio::sync::watch::channel(None).1, cx)
        });
    }
}

/// Whether `what` is on screen now. GPUI's test window also remembers where
/// things were before they went away, and that in two copies, one for every
/// other picture. So make the window bigger a few times: what is still there
/// moves along each time. (That's everything but the channel list, which keeps
/// its place.) Afterwards the window is as big as before.
fn shown(cx: &mut VisualTestContext, what: &'static str) -> bool {
    let whole = cx.update(|window, _| window.viewport_size());
    let mut places = Vec::new();
    for step in [3., 2., 1., 0.] {
        cx.simulate_resize(whole + size(px(60. * step), px(40. * step)));
        cx.run_until_parked();
        if let Some(place) = cx.debug_bounds(what)
            && !places.contains(&place)
        {
            places.push(place);
        }
    }
    places.len() > 2
}

fn place(cx: &mut VisualTestContext, what: &'static str) -> Bounds<Pixels> {
    cx.debug_bounds(what).expect(what)
}

fn click(cx: &mut VisualTestContext, what: &'static str) {
    let place = place(cx, what).center();
    cx.simulate_click(place, Modifiers::default());
    cx.run_until_parked();
}

fn resize(cx: &mut VisualTestContext, width: f32, height: f32) {
    cx.simulate_resize(size(px(width), px(height)));
    cx.run_until_parked();
}

fn overlap(a: Bounds<Pixels>, b: Bounds<Pixels>) -> bool {
    a.intersects(&b)
}

#[gpui::test]
fn a_stream_has_the_text_channel_next_to_it(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    assert!(shown(cx, "composer") && shown(cx, "scene"));
    assert!(!shown(cx, "stream") && !shown(cx, "hidden-stream"));

    window.watch_stella(cx);
    assert!(shown(cx, "stream") && !shown(cx, "scene"));
    assert!(shown(cx, "composer"), "no messages next to the stream");
    let (stream, composer) = (place(cx, "stream"), place(cx, "composer"));
    assert!(stream.right() < composer.left(), "{stream:?} {composer:?}");
    // The channel list made room for the stream.
    assert!(f32::from(stream.left()) < sidebar::WIDTH, "{stream:?}");
}

/// Viewers see how well the stream arrives, like whoever shares it sees how
/// it goes out: once there's something to tell, and in every window.
#[gpui::test]
fn viewers_see_how_the_stream_arrives(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.watch_stella(cx);
    assert!(!shown(cx, "stream-arrives"), "nothing has arrived yet");
    let before = place(cx, "stream");

    let arrives = |cx: &mut VisualTestContext, height, fps| {
        window.update(cx, |view, cx| {
            let width = height * 16 / 9;
            view.voice.pretended_arriving = Some(Arriving { width, height, fps });
            cx.notify();
        });
    };
    arrives(cx, 1440, 60);
    assert!(shown(cx, "stream-arrives"));
    assert_eq!(place(cx, "stream"), before, "the picture jumped");

    for (width, height) in [(1180., 760.), (760., 480.), (1000., 700.), (1920., 1080.)] {
        resize(cx, width, height);
        let what = format!("{width}×{height}");
        arrives(cx, 720, 5);
        let (text, volume) = (place(cx, "stream-arrives"), place(cx, "stream-volume"));
        assert!(text.top() >= place(cx, "stream").bottom(), "{what}");
        assert!(text.right() <= volume.left(), "{what}: {text:?} {volume:?}");
        let controls = place(cx, "stream-controls");
        assert!(text.is_contained_within(&controls), "{what}: {text:?}");
        for part in ["people-in-voice", "call-buttons"] {
            assert!(!overlap(controls, place(cx, part)), "{what}: over {part}");
        }
        // More digits don't push the volume around.
        arrives(cx, 1440, 60);
        assert_eq!(place(cx, "stream-volume"), volume, "{what}");
    }

    // On the whole screen, too.
    resize(cx, 1920., 1080.);
    click(cx, "theater");
    let middle = place(cx, "stream").center();
    cx.simulate_mouse_move(middle, None, Modifiers::default());
    cx.run_until_parked();
    let (text, controls) = (place(cx, "stream-arrives"), place(cx, "stream-controls"));
    assert!(text.is_contained_within(&controls), "{text:?}");
}

/// The owner wants everything about a stream in one place: at the bottom,
/// next to the microphone.
#[gpui::test]
fn a_streams_buttons_are_below_it_next_to_the_microphone(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.watch_stella(cx);
    for (width, height) in [(1180., 760.), (760., 480.), (1920., 1080.)] {
        resize(cx, width, height);
        let whole = format!("{width}×{height}");
        let stream = place(cx, "stream");
        assert!(f32::from(stream.size.height) > 150., "{whole}: {stream:?}");
        for name in ["stop-watching", "stream-volume", "mute", "leave-voice"] {
            let button = place(cx, name);
            assert!(button.top() >= stream.bottom(), "{whole}: {name}");
            assert!(button.bottom() <= px(height), "{whole}: {name}");
            assert!(button.right() <= px(width), "{whole}: {name}");
        }
        let (stop, mute) = (place(cx, "stop-watching"), place(cx, "mute"));
        assert!((stop.top() - mute.top()).abs() < px(60.), "{whole}");
        assert!(!overlap(
            place(cx, "stream-controls"),
            place(cx, "call-buttons")
        ));
        assert!(!overlap(
            place(cx, "people-in-voice"),
            place(cx, "call-buttons")
        ));
    }
}

#[gpui::test]
fn looking_at_the_channels_keeps_the_stream_for_later(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.watch_stella(cx);

    click(cx, "show-channels");
    assert!(shown(cx, "scene") && shown(cx, "hidden-stream"));
    assert!(!shown(cx, "stream"));

    // Two ways back.
    click(cx, "back-to-stream");
    assert!(shown(cx, "stream") && !shown(cx, "hidden-stream"));
    click(cx, "show-channels");
    click(cx, "live-2");
    assert!(shown(cx, "stream") && !shown(cx, "scene"));

    click(cx, "stop-watching");
    assert!(shown(cx, "scene"));
    assert!(!shown(cx, "stream") && !shown(cx, "hidden-stream"));
}

/// The mark next to a name doesn't look like a button: the owner's friends
/// didn't find how to watch.
#[gpui::test]
fn whoever_shares_has_a_button_to_watch_them(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    assert!(shown(cx, "invitations") && shown(cx, "watch-2"));

    click(cx, "watch-2");
    assert!(shown(cx, "stream") && !shown(cx, "scene"));
    // Then the way back is in its place.
    click(cx, "show-channels");
    assert!(shown(cx, "hidden-stream") && !shown(cx, "invitations"));
    click(cx, "stop-hidden-stream");
    assert!(shown(cx, "watch-2") && !shown(cx, "hidden-stream"));

    window.shares(cx, STELLA, None);
    assert!(!shown(cx, "invitations"), "the stream is over");
    window.shares(cx, ME, Some("Screen 1"));
    assert!(!shown(cx, "invitations"), "it's your own");
}

#[gpui::test]
fn buttons_to_watch_fit_and_cover_nothing(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    let title = "A very long title of a window ".repeat(4);
    for streams in 1..=5 {
        let id = streams + 1;
        let user = match streams {
            1 => user(STELLA, "stella"),
            2 => user(id, "Zoe with a very long name"),
            _ => friend(id),
        };
        window.event(cx, ServerEvent::UserJoined { user });
        window.shares(cx, id, Some(&title));
        for (width, height) in [(1180., 760.), (760., 480.), (1180., 480.), (1920., 1080.)] {
            resize(cx, width, height);
            let what = format!("{streams} streams, {width}×{height}");
            let (scene, list) = (place(cx, "scene"), place(cx, "invitations"));
            assert!(list.is_contained_within(&scene), "{what}: {list:?}");
            for part in [
                "people-in-voice",
                "call-buttons",
                "voice-status",
                "composer",
            ] {
                let part_at = place(cx, part);
                assert!(!overlap(list, part_at), "{what}: {list:?} over {part}");
            }
            // By name: "friend 04" comes before "stella".
            let first = place(cx, if streams > 2 { "watch-4" } else { "watch-2" });
            assert!(first.is_contained_within(&list), "{what}: {first:?}");
            if streams > 1 {
                let (row, button) = (place(cx, "invitation-3"), place(cx, "watch-3"));
                assert!(button.is_contained_within(&row), "{what}: {button:?}");
                assert_eq!(button.size, first.size, "{what}");
            }
        }
    }
}

#[gpui::test]
fn you_see_what_you_share(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    assert!(!shown(cx, "own-stream"));
    window.share(cx, "Chrome");
    for (width, height) in [(1180., 760.), (1920., 1080.)] {
        resize(cx, width, height);
        let what = format!("{width}×{height}");
        let (scene, own) = (place(cx, "scene"), place(cx, "own-stream"));
        assert!(own.size.height >= px(60.), "{what}: {own:?}");
        assert!(own.is_contained_within(&scene), "{what}: {own:?}");
        assert!(own.bottom() <= place(cx, "sharing").top(), "{what}");
        for part in ["people-in-voice", "invitations", "voice-status"] {
            assert!(!overlap(own, place(cx, part)), "{what}: over {part}");
        }
        if cx.update(|window, _| frame::has_buttons(window)) {
            assert!(own.top() >= place(cx, "window-buttons").bottom(), "{what}");
        }
    }

    // Large, by the small one or by the mark at your own name.
    for button in ["own-stream", "live-1"] {
        resize(cx, 1180., 760.);
        click(cx, button);
        assert!(shown(cx, "stream") && !shown(cx, "own-stream"), "{button}");
        assert!(shown(cx, "stop-share"), "{button}");
        assert!(!shown(cx, "stream-volume") && !shown(cx, "stream-silent"));
        for (width, height) in [(1180., 760.), (760., 480.)] {
            resize(cx, width, height);
            let (controls, stream) = (place(cx, "stream-controls"), place(cx, "stream"));
            assert!(controls.top() >= stream.bottom() && controls.right() <= px(width));
        }
        resize(cx, 1180., 760.);
        // Two ways back, and neither leaves it running behind the page.
        let back = match button {
            "own-stream" => "stop-watching",
            _ => "show-channels",
        };
        click(cx, back);
        assert!(shown(cx, "own-stream") && !shown(cx, "stream"), "{back}");
        assert!(!shown(cx, "hidden-stream"), "{back}");
    }

    // It goes away with the share, wherever you are.
    click(cx, "own-stream");
    window.update(cx, |view, cx| {
        view.voice.pretended_share = None;
        view.stop_share(cx);
    });
    assert!(shown(cx, "scene") && !shown(cx, "own-stream") && !shown(cx, "sharing"));
}

/// Pictures of your own stream are made only when they're asked for.
#[gpui::test]
fn your_own_stream_is_asked_for_only_while_its_drawn(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    let mirror = window.share(cx, "Chrome");
    let asked = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        mirror.asked()
    };
    // As sharp as the display (the test's has twice the pixels).
    let height = f32::from(place(cx, "own-stream").size.height);
    assert_eq!(asked(cx), Some((height * 2.) as u32));
    click(cx, "own-stream");
    assert_eq!(asked(cx), Some(u32::MAX));

    // Not while a friend's stream has its place.
    click(cx, "stop-watching");
    window.watch_stella(cx);
    mirror.forget();
    window.update(cx, |_, cx| cx.notify());
    assert_eq!(asked(cx), None);
}

/// On Windows the system moves the window, but only if the app doesn't keep
/// the press on its top to itself.
#[gpui::test]
fn the_top_moves_the_window(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    let moves = |cx: &mut VisualTestContext, area: &'static str| {
        let at = place(cx, area).center();
        assert!(frame::moves_when_pressed(at, cx), "{area}");
    };
    moves(cx, "server-name");
    moves(cx, "voice-title");
    window.watch_stella(cx);
    moves(cx, "stream-title");
    click(cx, "chat-beside-stream");
    moves(cx, "stream-title");
    window.update(cx, |view, cx| view.leave_voice(cx));
    moves(cx, "no-call");
}

/// The cross in the corner closes Nerve. On the chat's panel it looked as if
/// it closed the chat.
#[gpui::test]
fn the_windows_buttons_lie_on_no_panel(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.watch_stella(cx);
    if !cx.update(|window, _| frame::has_buttons(window)) {
        return; // the system draws them
    }
    let panels = ["chat-beside", "stream"];
    for (width, height) in [(1180., 760.), (1000., 480.), (760., 480.), (1920., 1080.)] {
        resize(cx, width, height);
        let what = format!("{width}×{height}");
        let buttons = place(cx, "window-buttons");
        // In the corner, whether or not there's a chat below.
        assert_eq!(buttons.right(), px(width - 12.), "{what}");
        assert_eq!(buttons.top(), px(13.), "{what}");
        for panel in &panels[usize::from(width < 1000.)..] {
            let panel_at = place(cx, panel);
            assert!(panel_at.top() >= buttons.bottom(), "{what}: {panel}");
        }
        assert!(!overlap(buttons, place(cx, "stream-title")), "{what}");
    }

    resize(cx, 1180., 760.);
    let beside = place(cx, "stream").size;
    click(cx, "hide-chat");
    assert!(shown(cx, "stream") && !shown(cx, "chat-beside"));
    let alone = place(cx, "stream").size;
    assert!(alone.width > beside.width && alone.height == beside.height);
    assert!(shown(cx, "chat-beside-stream"), "no way to get it back");
}

#[gpui::test]
fn the_text_channel_next_to_a_stream_can_be_hidden(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.watch_stella(cx);
    let on_stream = |cx: &mut VisualTestContext| {
        let read = |view: &ChatView, _: &gpui::App| view.stream_focus.clone();
        let focus = window.view.read_with(cx, read);
        cx.update(|window, _| focus.is_focused(window))
    };
    let saved = || config::load_voice(window.config.path()).chat_beside_stream;
    cx.simulate_input("half a mess");
    let beside = place(cx, "stream").size.width;

    click(cx, "chat-beside-stream");
    assert!(shown(cx, "stream") && !shown(cx, "composer"));
    assert!(place(cx, "stream").size.width > beside + px(250.));
    assert!(on_stream(cx), "push-to-talk and Escape need the keyboard");
    assert!(!saved(), "forgotten at the next start");
    // The next stream comes without it, too.
    click(cx, "stop-watching");
    assert!(shown(cx, "composer"), "only next to a stream");
    window.watch_stella(cx);
    assert!(shown(cx, "stream") && !shown(cx, "composer"));

    click(cx, "chat-beside-stream");
    assert!(shown(cx, "stream") && shown(cx, "composer"));
    assert!(!on_stream(cx) && saved());
    cx.simulate_input("age");
    let read = |view: &ChatView, cx: &gpui::App| view.composer.read(cx).value().to_string();
    assert_eq!(window.view.read_with(cx, read), "half a message");

    // Without room for it, there's nothing to choose.
    resize(cx, 800., 700.);
    assert!(!shown(cx, "composer") && !shown(cx, "chat-beside-stream"));
}

#[gpui::test]
fn a_dot_tells_of_messages_behind_a_stream(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.watch_stella(cx);
    window.message(cx, STELLA, TEXT);
    assert!(!shown(cx, "unseen"), "it's next to the stream");

    click(cx, "chat-beside-stream");
    window.message(cx, ME, TEXT);
    window.message(cx, STELLA, TEXT + 100);
    assert!(!shown(cx, "unseen"), "yours, or in another channel");
    window.message(cx, STELLA, TEXT);
    assert!(shown(cx, "unseen"));
    let (dot, button) = (place(cx, "unseen"), place(cx, "chat-beside-stream"));
    assert!(dot.is_contained_within(&button), "{dot:?} {button:?}");

    click(cx, "chat-beside-stream");
    assert!(shown(cx, "composer") && !shown(cx, "unseen"));
    click(cx, "chat-beside-stream");
    assert!(!shown(cx, "unseen"), "seen by now");
}

#[gpui::test]
fn the_channels_return_when_the_stream_ends(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.watch_stella(cx);
    window.update(cx, |view, cx| {
        let state = in_voice(STELLA, None);
        view.apply_event(ServerEvent::VoiceState { state }, cx);
    });
    assert!(shown(cx, "composer") && shown(cx, "scene"));
    assert!(!shown(cx, "stream") && !shown(cx, "hidden-stream"));
}

#[gpui::test]
fn a_new_version_is_offered_above_your_name(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    assert!(!shown(cx, "update"));

    let version = || Version::new(0, 10, 12);
    window.update(cx, |view, _| {
        view.update.found = Some(Update::Installed(version()));
    });
    assert!(shown(cx, "update") && shown(cx, "restart"));
    for (width, height) in [(1180., 760.), (760., 480.)] {
        resize(cx, width, height);
        let (notice, button) = (place(cx, "update"), place(cx, "restart"));
        assert!(f32::from(notice.right()) <= sidebar::WIDTH, "{notice:?}");
        assert!(notice.contains(&button.origin) && button.right() < notice.right());
        assert!(notice.bottom() < place(cx, "sign-out").top(), "{notice:?}");
    }

    // Nothing to start if it couldn't be installed.
    window.update(cx, |view, _| {
        let why = "access denied".into();
        let version = version();
        view.update.found = Some(Update::Refused { version, why });
    });
    assert!(shown(cx, "update") && !shown(cx, "restart"));
}

#[gpui::test]
fn switches_people_and_streams_have_sounds(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    assert_eq!(window.heard(), [], "who was there already comes silently");

    for (button, sound) in [
        ("mute", Sound::Muted),
        ("mute", Sound::Unmuted),
        ("deafen", Sound::Deafened),
        ("deafen", Sound::Undeafened),
    ] {
        click(cx, button);
        assert_eq!(window.heard(), [sound], "{button}");
    }

    let state = in_voice(STELLA, None);
    window.event(cx, ServerEvent::VoiceState { state });
    assert_eq!(window.heard(), [Sound::StreamStopped]);
    window.event(cx, ServerEvent::VoiceLeft { user_id: STELLA });
    assert_eq!(window.heard(), [Sound::SomeoneLeft]);
    let state = in_voice(STELLA, None);
    window.event(cx, ServerEvent::VoiceState { state });
    assert_eq!(window.heard(), [Sound::SomeoneJoined]);

    // All of them can be switched off, and stay so after a restart.
    click(cx, "voice-settings");
    let (panel, switch) = (place(cx, "audio-panel"), place(cx, "sounds"));
    assert!(
        switch.is_contained_within(&panel),
        "{switch:?} in {panel:?}"
    );
    click(cx, "sounds");
    assert!(!config::load_voice(window.config.path()).sounds);
    click(cx, "mute");
    window.event(cx, ServerEvent::VoiceLeft { user_id: STELLA });
    assert_eq!(window.heard(), []);
    window.message(cx, STELLA, TEXT + 100);
    assert_eq!(window.heard(), [Sound::Message], "has its own switch");

    window.update(cx, |view, cx| view.change_settings(|s| s.sounds = true, cx));
    click(cx, "leave-voice");
    assert_eq!(window.heard(), [Sound::Left]);
}

#[gpui::test]
fn your_picture_can_be_changed_above_your_name(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    for (width, height) in [(1180., 760.), (760., 480.)] {
        resize(cx, width, height);
        click(cx, "me");
        assert!(shown(cx, "choose-picture"));
        assert!(!shown(cx, "remove-picture"), "it's the animal already");
        let panel = place(cx, "profile");
        assert!(panel.top() > px(0.) && f32::from(panel.right()) <= sidebar::WIDTH);
        assert!(panel.bottom() <= place(cx, "sign-out").top(), "{panel:?}");
        assert!(place(cx, "choose-picture").is_contained_within(&panel));
        click(cx, "me");
        assert!(!shown(cx, "profile"));
    }

    // As when the server has it, with the picture already here.
    let photo = image::RgbaImage::from_pixel(256, 256, image::Rgba([9; 4]));
    art::set_photo(ME, "abc".into(), photo);
    let mut with_picture = user(ME, "me");
    with_picture.avatar = Some("abc".into());
    let news = |user: &User| ServerEvent::UserUpdated { user: user.clone() };
    window.event(cx, news(&with_picture));
    assert_eq!(art::photo_name(ME).as_deref(), Some("abc"));
    resize(cx, 760., 480.);
    click(cx, "me");
    let panel = place(cx, "profile");
    assert!(panel.top() > px(0.), "too high: {panel:?}");
    assert!(place(cx, "remove-picture").is_contained_within(&panel));

    // One from the server's set isn't theirs to remove.
    with_picture.avatar_given = true;
    window.event(cx, news(&with_picture));
    assert_eq!(art::photo_name(ME).as_deref(), Some("abc"));
    assert!(!shown(cx, "remove-picture"));

    // Changed on another device: this one's picture is gone at once.
    window.event(cx, news(&user(ME, "me")));
    assert_eq!(art::photo_name(ME), None);
    assert!(!shown(cx, "remove-picture"));
}

#[gpui::test]
fn your_version_is_above_your_name(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    click(cx, "me");
    for (width, height) in [(1180., 760.), (760., 480.)] {
        resize(cx, width, height);
        if !shown(cx, "profile") {
            click(cx, "me");
        }
        let panel = place(cx, "profile");
        assert!(panel.top() > px(0.), "too high: {panel:?}");
        assert!(place(cx, "version").is_contained_within(&panel));
    }
    window.update(cx, |view, cx| {
        assert_eq!(view.version_text(cx), "Nerve, a test build");
    });
}

#[gpui::test]
fn a_file_that_is_no_picture_changes_nothing(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    cx.executor().allow_parking();
    let file = window.config.path().join("list.png");
    std::fs::write(&file, "shopping list").unwrap();
    window.update(cx, |view, cx| view.use_picture(Some(file), cx));
    let busy = |cx: &mut VisualTestContext| window.view.read_with(cx, |v, _| v.profile.busy);
    let start = std::time::Instant::now();
    while busy(cx) {
        assert!(start.elapsed().as_secs() < 5, "never finished");
        std::thread::sleep(std::time::Duration::from_millis(10));
        cx.run_until_parked();
    }
    let me = |cx: &mut VisualTestContext| window.view.read_with(cx, |v, _| v.chat.me.clone());
    assert_eq!(me(cx).unwrap().avatar, None);
}

#[gpui::test]
fn messages_you_dont_see_have_a_sound(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    let elsewhere = TEXT + 100;
    window.message(cx, STELLA, TEXT);
    assert_eq!(window.heard(), [], "it's in front of you");
    window.message(cx, STELLA, elsewhere);
    assert_eq!(window.heard(), [Sound::Message]);

    cx.deactivate_window();
    window.message(cx, STELLA, TEXT);
    assert_eq!(
        window.heard(),
        [Sound::Message],
        "you're in another program"
    );
    window.message(cx, ME, TEXT);
    assert_eq!(window.heard(), [], "your own, from another device");
    // Many at once make one sound.
    window.message(cx, STELLA, TEXT);
    for _ in 0..3 {
        window.event(cx, hi(STELLA, TEXT));
    }
    assert_eq!(window.heard(), [Sound::Message]);

    // The bell switches it off, and lets you hear it when it's back on.
    for (width, height) in [(1180., 760.), (760., 480.)] {
        resize(cx, width, height);
        let (bell, people) = (place(cx, "message-sound"), place(cx, "people"));
        assert!(!overlap(bell, people), "{bell:?} {people:?}");
        assert!(f32::from(bell.left()) > sidebar::WIDTH, "{bell:?}");
        click(cx, "message-sound");
        window.message(cx, STELLA, elsewhere);
        assert_eq!(window.heard(), []);
        click(cx, "message-sound");
        assert_eq!(window.heard(), [Sound::Message]);
    }
}

/// The server from last time may be gone for good. Without a way out, the app
/// would show an empty window on every start.
#[gpui::test]
fn you_can_leave_a_server_that_never_answers(cx: &mut TestAppContext) {
    let (window, cx) = Window::start(None, cx);
    assert!(shown(cx, "banner"));
    for (width, height) in [(1180., 760.), (760., 480.)] {
        resize(cx, width, height);
        let button = place(cx, "sign-out");
        assert!(f32::from(button.right()) <= sidebar::WIDTH, "{button:?}");
        assert!(f32::from(button.bottom()) <= height, "{button:?}");
    }

    let left = std::rc::Rc::new(std::cell::Cell::new(false));
    cx.update(|_, cx| {
        let left = left.clone();
        cx.subscribe(&window.view, move |_, event, _| {
            let ChatEvent::SignedOut { notice } = event;
            left.set(notice.is_none());
        })
        .detach();
    });
    click(cx, "sign-out");
    assert!(left.get(), "the sign-in screen doesn't come");
    // The next start asks, too, and suggests the same server and name.
    let saved = config::load(window.config.path()).unwrap();
    assert_eq!(saved.token, None);
    assert_eq!(saved.username, "me");
}

/// The window's own keys (push-to-talk where it can't be read system-wide)
/// only arrive while something in the window has the keyboard.
#[gpui::test]
fn the_keyboard_goes_to_the_stream_only_without_a_text_field(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    let on_stream = |cx: &mut VisualTestContext| {
        let focus = window
            .view
            .read_with(cx, |view, _| view.stream_focus.clone());
        cx.update(|window, _| focus.is_focused(window))
    };
    let typed = |cx: &mut VisualTestContext| {
        let read = |view: &ChatView, cx: &gpui::App| view.composer.read(cx).value().to_string();
        window.view.read_with(cx, read)
    };
    window.watch_stella(cx);
    assert!(!on_stream(cx));
    cx.simulate_input("hi");
    assert_eq!(typed(cx), "hi", "the text field next to the stream");

    // Too narrow for messages next to a stream.
    resize(cx, 900., 700.);
    assert!(on_stream(cx));
    resize(cx, 1180., 760.);
    assert!(!on_stream(cx));
    cx.simulate_input(" there");
    assert_eq!(typed(cx), "hi there");

    // Full screen: nothing but the stream.
    window.update(cx, |view, cx| {
        view.voice.theater = true;
        cx.notify();
    });
    assert!(on_stream(cx));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!on_stream(cx) && !window.view.read_with(cx, |v, _| v.theater()));
}

/// If the stream ends in full screen, the window must not stay that way: it
/// has no title bar there.
#[gpui::test]
fn full_screen_ends_with_the_stream(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.watch_stella(cx);
    click(cx, "theater");
    assert!(cx.update(|window, _| window.is_fullscreen()));
    window.update(cx, |view, cx| {
        let state = in_voice(STELLA, None);
        view.apply_event(ServerEvent::VoiceState { state }, cx);
    });
    cx.run_until_parked();
    assert!(!cx.update(|window, _| window.is_fullscreen()));
}

/// A silent stream says so, instead of leaving viewers to search for the
/// reason in their own settings.
#[gpui::test]
fn viewers_get_a_volume_or_learn_that_there_is_no_sound(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.watch_stella(cx);
    assert!(shown(cx, "stream-volume") && !shown(cx, "stream-silent"));

    window.update(cx, |view, cx| {
        let mut state = in_voice(STELLA, Some("Screen 1"));
        state.stream.as_mut().unwrap().sound = false;
        view.apply_event(ServerEvent::VoiceState { state }, cx);
    });
    assert!(shown(cx, "stream-silent") && !shown(cx, "stream-volume"));
}

#[gpui::test]
fn the_computers_sound_is_shared_unless_switched_off(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.update(cx, |view, cx| {
        view.voice.share_panel = Some(SharePanel::with_nothing_to_share());
        cx.notify();
    });
    let on = |cx: &mut VisualTestContext| window.view.read_with(cx, |v, _| v.voice.share_sound);
    assert!(on(cx) && shown(cx, "sound-hint"));
    let panel = place(cx, "share-panel");
    for part in ["share-sound", "sound-hint"] {
        let place = place(cx, part);
        assert!(place.is_contained_within(&panel), "{part}: {place:?}");
    }
    click(cx, "share-sound");
    assert!(!on(cx) && !shown(cx, "sound-hint"));
    click(cx, "share-sound");
    assert!(on(cx));
}

#[gpui::test]
fn every_quality_can_be_chosen(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.update(cx, |view, cx| {
        view.voice.share_panel = Some(SharePanel::with_nothing_to_share());
        cx.notify();
    });
    let chosen = |cx: &mut VisualTestContext| window.view.read_with(cx, |v, _| v.voice.quality);
    assert_eq!(chosen(cx), Quality::FULL_HD_60);
    let panel = place(cx, "share-panel");
    for (label, quality) in [
        ("1440p 60 fps", Quality::QUAD_HD_60),
        ("1440p 30 fps", Quality::QUAD_HD_30),
        ("720p 30 fps", Quality::HD_30),
        ("1080p 60 fps", Quality::FULL_HD_60),
    ] {
        let place = place(cx, label);
        assert!(place.is_contained_within(&panel), "{label}: {place:?}");
        assert!(f32::from(place.size.width) >= 100., "{label}: {place:?}");
        click(cx, label);
        assert_eq!(chosen(cx), quality, "{label}");
    }
}

#[gpui::test]
fn panels_open_and_close_with_their_buttons(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    let open = |cx: &mut VisualTestContext, panel| {
        let view = &window.view;
        view.read_with(cx, |v, _| v.is_open(panel))
    };
    for (button, panel, name) in [
        ("voice-settings", Panel::Audio, "audio-panel"),
        ("people", Panel::People, "members"),
        ("person-2", Panel::Volume(STELLA), "volume"),
        ("me", Panel::Profile, "profile"),
    ] {
        click(cx, button);
        assert!(open(cx, panel), "{button} doesn't open anything");
        let whole = cx.update(|window, _| window.viewport_size());
        let shown = place(cx, name);
        let inside = Bounds::new(gpui::Point::default(), whole);
        assert!(shown.is_contained_within(&inside), "{name}: {shown:?}");

        click(cx, button);
        assert!(!open(cx, panel), "{button} doesn't close it");
        click(cx, button);
        assert!(open(cx, panel), "{button} works only once");
        // Next to it.
        cx.simulate_click(gpui::point(px(600.), px(20.)), Modifiers::default());
        cx.run_until_parked();
        assert!(!open(cx, panel), "{name} stays");
        click(cx, button);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(!open(cx, panel), "{name}: Escape doesn't close it");
    }

    // Only one at a time.
    click(cx, "people");
    click(cx, "voice-settings");
    assert!(open(cx, Panel::Audio) && !open(cx, Panel::People));
}

#[gpui::test]
fn noise_suppression_has_three_levels(cx: &mut TestAppContext) {
    use nerve_voice::NoiseSuppression::{Off, Standard, Strong};
    let (window, cx) = Window::open(cx);
    let chosen = |cx: &mut VisualTestContext| {
        let view = &window.view;
        view.read_with(cx, |v, _| v.voice.settings.noise_suppression)
    };
    assert_eq!(chosen(cx), Strong, "unless somebody wants it otherwise");
    click(cx, "voice-settings");
    let panel = place(cx, "audio-panel");
    for (button, noise) in [
        ("noise-off", Off),
        ("noise-standard", Standard),
        ("noise-strong", Strong),
    ] {
        assert!(place(cx, button).is_contained_within(&panel), "{button}");
        click(cx, button);
        assert_eq!(chosen(cx), noise);
        let saved = config::load_voice(window.config.path());
        assert_eq!(saved.noise_suppression, noise, "after a restart");
    }
}

/// Nobody's place depends on who is speaking: otherwise people would jump
/// around all the time.
#[gpui::test]
fn speaking_moves_nobody(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.fill_channel(cx, 4);
    const EVERYONE: [&str; 4] = ["person-1", "person-2", "person-3", "person-4"];
    let before = EVERYONE.map(|person| place(cx, person));
    let speaking = ServerEvent::VoiceSpeaking {
        user_id: STELLA,
        speaking: true,
    };
    window.update(cx, |view, cx| {
        view.apply_event(speaking, cx);
        cx.notify();
    });
    let people = window
        .view
        .read_with(cx, |v, _| v.chat.in_voice(VOICE)[3].speaking);
    assert!(people, "stella isn't speaking");
    assert_eq!(EVERYONE.map(|person| place(cx, person)), before);
}

#[gpui::test]
fn a_full_channel_covers_neither_buttons_nor_messages(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    for people in [2, 5, 6, 14, 15, 30] {
        window.fill_channel(cx, people);
        for (width, height) in [(1180., 760.), (760., 480.), (1920., 1080.)] {
            resize(cx, width, height);
            let what = format!("{people} people, {width}×{height}");
            let crowd = place(cx, "people-in-voice");
            let scene = place(cx, "scene");
            assert!(crowd.is_contained_within(&scene), "{what}: {crowd:?}");
            for part in ["call-buttons", "voice-status", "composer"] {
                let part_at = place(cx, part);
                assert!(!overlap(crowd, part_at), "{what}: {crowd:?} over {part}");
            }
            let buttons = place(cx, "call-buttons");
            assert!(buttons.is_contained_within(&scene), "{what}: {buttons:?}");
        }
    }
    // In a window as it opens (on Windows, its invisible frame takes a bit),
    // everyone can be seen without scrolling.
    resize(cx, 1164., 751.);
    let crowd = place(cx, "people-in-voice");
    for person in ["person-1", "person-2", "person-3", "person-17", "person-30"] {
        let place = place(cx, person);
        assert!(place.is_contained_within(&crowd), "{person}: {place:?}");
    }
}

/// The landscape is the same for every channel; only the name changes.
#[gpui::test]
fn without_a_call_the_messages_get_all_the_room(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    let with_call = place(cx, "scene").size.height;
    assert!(with_call > px(200.));
    window.update(cx, |view, cx| view.leave_voice(cx));
    assert!(shown(cx, "no-call-bar") && !shown(cx, "scene"));
    assert!(place(cx, "no-call-bar").size.height < px(60.));
    assert!(shown(cx, "composer") && shown(cx, "people"));
}

/// Long messages take several lines instead of leaving the window, next to a
/// stream too.
#[gpui::test]
fn long_messages_wrap(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    let message = |id, content: String| Message {
        id,
        channel_id: TEXT,
        author_id: STELLA,
        content,
        reply_to: None,
        created_at: 0,
        edited_at: Some(1),
        pictures: Vec::new(),
    };
    window.update(cx, |view, _| {
        let page = vec![
            message(1, "https://example.org/".to_string() + &"long".repeat(35)),
            message(2, "a long story ".repeat(12)),
            message(3, "short".into()),
        ];
        view.chat.latest_loaded(TEXT, page, 50);
        view.sync_rows();
    });
    for watching in [false, true] {
        if watching {
            window.watch_stella(cx);
        }
        for (width, height) in [(1180., 760.), (1920., 1080.)] {
            resize(cx, width, height);
            let line = place(cx, "text-3").size.height;
            for long in ["text-1", "text-2"] {
                let text = place(cx, long);
                let what = format!("{long}, {width}×{height}, stream: {watching}");
                assert!(text.right() <= px(width - 16.), "{what}: {text:?}");
                assert!(text.size.height >= line * 2., "{what}: {text:?}");
            }
        }
    }
}

/// Who is in a voice channel is shown inside of its card, whether it's one
/// person or thirty.
fn right_click(cx: &mut VisualTestContext, what: &'static str) {
    let at = place(cx, what).center();
    cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::default());
    cx.run_until_parked();
}

/// Whose name is being typed, and what is in the field.
fn naming(window: &Window, cx: &mut VisualTestContext) -> Option<(Named, String)> {
    let read = |view: &ChatView, cx: &gpui::App| {
        let naming = view.naming.as_ref()?;
        Some((naming.what, naming.input.read(cx).value().to_string()))
    };
    window.view.read_with(cx, read)
}

#[gpui::test]
fn admins_make_channels_of_both_kinds(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    assert!(!shown(cx, "new-channel") && !shown(cx, "new-voice-channel"));
    window.become_admin(cx);
    for (button, kind, above, below) in [
        (
            "new-voice-channel",
            ChannelKind::Voice,
            "voice-channel-2",
            "new-channel",
        ),
        ("new-channel", ChannelKind::Text, "channel-1", "me"),
    ] {
        click(cx, button);
        let expected = Some((Named::New(kind), String::new()));
        assert_eq!(naming(&window, cx), expected, "{button}");
        let field = place(cx, "channel-name");
        // Where the channel will be.
        assert!(field.top() >= place(cx, above).bottom(), "{button}");
        assert!(field.bottom() <= place(cx, below).top(), "{button}");
        cx.simulate_input("Кино");
        assert_eq!(naming(&window, cx).unwrap().1, "Кино");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(naming(&window, cx), None);
        // And the keyboard is back at the messages.
        cx.simulate_input("x");
    }
    let read = |view: &ChatView, cx: &gpui::App| view.composer.read(cx).value().to_string();
    assert_eq!(window.view.read_with(cx, read), "xx");
}

#[gpui::test]
fn a_right_click_renames_or_deletes_a_channel(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    let menu = |cx: &mut VisualTestContext| shown(cx, "channel-menu");
    right_click(cx, "channel-1");
    assert!(!menu(cx), "for admins only");

    window.become_admin(cx);
    window.update(cx, |view, _| view.voice.forget_call());
    for (row, id, name) in [
        ("channel-1", TEXT, "general"),
        ("voice-channel-2", VOICE, "General"),
    ] {
        right_click(cx, row);
        // The window moves, the menu stays where the mouse was.
        assert!(cx.debug_bounds("channel-menu").is_some(), "{row}");
        assert!(
            window
                .view
                .read_with(cx, |v, _| v.is_open(Panel::Channel(id)))
        );
        let joined = window.view.read_with(cx, |v, _| v.voice.channel());
        assert_eq!(joined, None, "a right click isn't a click");

        click(cx, "rename-channel");
        assert_eq!(
            naming(&window, cx),
            Some((Named::Existing(id), name.into()))
        );
        assert!(
            !window
                .view
                .read_with(cx, |v, _| v.is_open(Panel::Channel(id)))
        );
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        right_click(cx, row);
        click(cx, "delete-channel");
        let asked = |view: &ChatView, _: &gpui::App| view.is_open(Panel::Channel(id));
        assert!(window.view.read_with(cx, asked), "gone without asking");
        click(cx, "keep-channel");
        assert!(!window.view.read_with(cx, asked));
        assert!(
            window
                .view
                .read_with(cx, |v, _| v.chat.channel(id).is_some())
        );
    }
}

#[gpui::test]
fn renamed_and_deleted_channels_leave_nothing_behind(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    let placeholder = |cx: &mut VisualTestContext| {
        window
            .view
            .read_with(cx, |view, _| view.placeholder.clone())
    };
    assert_eq!(placeholder(cx), "Message #general");
    let update = |cx: &mut VisualTestContext, event| {
        let event = GatewayUpdate::Event(Box::new(event));
        window.update(cx, |view, cx| view.on_gateway(event, cx));
    };
    let channel = channel(TEXT, "chatter", ChannelKind::Text);
    update(cx, ServerEvent::ChannelUpdated { channel });
    assert_eq!(placeholder(cx), "Message #chatter");

    let gone = ServerEvent::ChannelDeleted { channel_id: TEXT };
    update(cx, gone);
    let current = window.view.read_with(cx, |view, _| view.current);
    assert_eq!(current, None, "the last one");
    assert_eq!(placeholder(cx), "No channel to write in");
}

#[gpui::test]
fn everyones_faces_stay_on_the_channels_card(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    const FACES: [&str; 4] = ["in-2-0", "in-2-1", "in-2-2", "in-2-3"];
    let mut before = None;
    for people in [2, 3, 4, 12, 30] {
        window.fill_channel(cx, people);
        let card = place(cx, "voice-channel-2");
        let faces = FACES.map(|face| cx.debug_bounds(face));
        let mut parts: Vec<_> = faces.into_iter().flatten().collect();
        parts.extend(cx.debug_bounds("more-in-2"));
        assert!(parts.len() > 1, "{people} people");
        for part in &parts {
            assert!(part.is_contained_within(&card), "{people}: {part:?}");
        }
        assert_ne!(before.replace(parts.clone()), Some(parts), "{people}");
    }
}
