//! What the window shows, checked in GPUI's simulated window: nothing
//! appears on the screen, and nothing is sent or recorded.

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, px};
use gpui_component::Root;
use nerve_app::client::Api;
use nerve_proto::{Channel, ChannelKind, Role, ServerEvent, StreamInfo, User, VoiceState};
use nerve_voice::stream::Quality;

use super::super::Globals;
use super::ChatView;
use super::stream::SharePanel;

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

/// The main screen, in a voice channel with stella, who shares her screen.
struct Window {
    view: Entity<ChatView>,
    _runtime: tokio::runtime::Runtime,
    _config: tempfile::TempDir,
}

impl Window {
    fn open(cx: &mut TestAppContext) -> (Self, &mut VisualTestContext) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let config = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(Globals {
                runtime: runtime.handle().clone(),
                config_dir: config.path().to_owned(),
            });
        });
        // Nothing listens there: the window stays offline, with the state below.
        let api = Api::new("http://127.0.0.1:9").unwrap();
        let mut view = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let chat = gpui::AppContext::new(cx, |cx| {
                ChatView::new(api, Some(user(ME, "me")), window, cx)
            });
            view = Some(chat.clone());
            Root::new(chat, window, cx)
        });
        let window = Self {
            view: view.unwrap(),
            _runtime: runtime,
            _config: config,
        };
        window.update(cx, |view, cx| {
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
        (window, cx)
    }

    fn update(
        &self,
        cx: &mut VisualTestContext,
        f: impl FnOnce(&mut ChatView, &mut gpui::Context<ChatView>),
    ) {
        self.view.update(cx, f);
        cx.run_until_parked();
    }

    fn watch_stella(&self, cx: &mut VisualTestContext) {
        self.update(cx, |view, cx| {
            view.open_stream(STELLA, tokio::sync::watch::channel(None).1, cx)
        });
    }
}

/// Whether `what` is on screen now. GPUI's test window also remembers where
/// things were before they went away, so make the window wider: only what is
/// still there (and reaches towards the right side) moves along.
fn shown(cx: &mut VisualTestContext, what: &'static str) -> bool {
    let mut size = cx.update(|window, _| window.viewport_size());
    size.width += px(300.);
    cx.simulate_resize(size);
    cx.run_until_parked();
    cx.debug_bounds(what)
        .is_some_and(|b| size.width - b.right() < px(300.))
}

fn click(cx: &mut VisualTestContext, what: &'static str) {
    let place = cx.debug_bounds(what).expect(what).center();
    cx.simulate_click(place, Modifiers::default());
    cx.run_until_parked();
}

#[gpui::test]
fn a_stream_takes_the_place_of_the_text_channel(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    assert!(shown(cx, "composer") && shown(cx, "members"));
    assert!(!shown(cx, "stream") && !shown(cx, "hidden-stream"));

    window.watch_stella(cx);
    assert!(!shown(cx, "composer"), "the text channel is still there");
    assert!(!shown(cx, "members"), "the member list is still there");
    // Everything right of the channel list, top to bottom.
    assert!(shown(cx, "stream"));
    let stream = cx.debug_bounds("stream").unwrap();
    let whole = cx.update(|window, _| window.viewport_size());
    assert_eq!(f32::from(stream.origin.x), 240.);
    assert_eq!(stream.size.height, whole.height);
    assert_eq!(stream.origin.x + stream.size.width, whole.width);
}

#[gpui::test]
fn reading_a_text_channel_keeps_the_stream_for_later(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.watch_stella(cx);

    click(cx, "channel-1");
    assert!(shown(cx, "composer") && shown(cx, "hidden-stream"));
    assert!(!shown(cx, "stream"));

    click(cx, "live-2");
    assert!(shown(cx, "stream") && !shown(cx, "composer"));

    // Once more on LIVE: stop watching.
    click(cx, "live-2");
    assert!(shown(cx, "composer"));
    assert!(!shown(cx, "stream") && !shown(cx, "hidden-stream"));
}

#[gpui::test]
fn the_text_channel_returns_when_the_stream_ends(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    window.watch_stella(cx);
    window.update(cx, |view, cx| {
        let state = in_voice(STELLA, None);
        view.apply_event(ServerEvent::VoiceState { state }, cx);
    });
    assert!(shown(cx, "composer") && shown(cx, "members"));
    assert!(!shown(cx, "stream") && !shown(cx, "hidden-stream"));
}

/// The window's own keys (push-to-talk where it can't be read system-wide)
/// only arrive while something in the window has the keyboard.
#[gpui::test]
fn the_keyboard_follows_the_stream_and_comes_back(cx: &mut TestAppContext) {
    let (window, cx) = Window::open(cx);
    let on_stream = |cx: &mut VisualTestContext| {
        let focus = window
            .view
            .read_with(cx, |view, _| view.stream_focus.clone());
        cx.update(|window, _| focus.is_focused(window))
    };
    window.watch_stella(cx);
    assert!(on_stream(cx));

    click(cx, "channel-1");
    assert!(!on_stream(cx));
    cx.simulate_input("hi");
    let typed = window
        .view
        .read_with(cx, |view, cx| view.composer.read(cx).value().to_string());
    assert_eq!(typed, "hi");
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
    assert!(on(cx));
    // It all fits into the channel list, 240 wide.
    for part in ["share-sound", "sound-hint"] {
        let place = cx.debug_bounds(part).expect(part);
        assert!(f32::from(place.right()) <= 240. - 12., "{part}: {place:?}");
    }
    click(cx, "share-sound");
    assert!(!on(cx));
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
    for (label, quality) in [
        ("1440p 60 fps", Quality::QUAD_HD_60),
        ("1440p 30 fps", Quality::QUAD_HD_30),
        ("720p 30 fps", Quality::HD_30),
        ("1080p 60 fps", Quality::FULL_HD_60),
    ] {
        let place = cx.debug_bounds(label).expect(label);
        assert!(f32::from(place.right()) <= 240. - 12., "{label}: {place:?}");
        assert!(f32::from(place.size.width) >= 100., "{label}: {place:?}");
        click(cx, label);
        assert_eq!(chosen(cx), quality, "{label}");
    }
}
