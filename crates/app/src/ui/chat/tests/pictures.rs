//! Pictures in the chat, and those on their way to the server.

use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{ClipboardEntry, ClipboardItem, ExternalPaths, FileDropEvent, ImageFormat, point};
use image::{DynamicImage, Rgb, RgbImage, Rgba, RgbaImage};
use nerve_app::client::Copy;
use nerve_proto::{PICTURES_PER_MESSAGE, Picture, PictureFormat};

use super::super::Connection;
use super::*;

fn file(picture: impl Into<DynamicImage>, format: image::ImageFormat) -> Vec<u8> {
    let mut file = std::io::Cursor::new(Vec::new());
    picture.into().write_to(&mut file, format).unwrap();
    file.into_inner()
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let picture = RgbImage::from_fn(width, height, |x, y| Rgb([x as u8, y as u8, 80]));
    file(picture, image::ImageFormat::Png)
}

/// Changes its color with every picture, 50 ms each.
fn gif(pictures: u8) -> Vec<u8> {
    let mut file = Vec::new();
    let mut encoder = image::codecs::gif::GifEncoder::new(&mut file);
    let endless = image::codecs::gif::Repeat::Infinite;
    encoder.set_repeat(endless).unwrap();
    for n in 0..pictures {
        let picture = RgbaImage::from_pixel(120, 80, Rgba([n * 20 + 20, 0, 0, 255]));
        let delay = image::Delay::from_numer_denom_ms(50, 1);
        let frame = image::Frame::from_parts(picture, 0, 0, delay);
        encoder.encode_frame(frame).unwrap();
    }
    drop(encoder);
    file
}

fn picture(id: &str, width: u32, height: u32) -> Picture {
    Picture {
        id: id.into(),
        name: format!("{id}.png"),
        format: PictureFormat::Png,
        size: 1234,
        width,
        height,
        moves: false,
    }
}

fn moving(id: &str) -> Picture {
    Picture {
        format: PictureFormat::Gif,
        moves: true,
        ..picture(id, 120, 80)
    }
}

fn message(id: i64, content: &str, pictures: &[Picture]) -> Message {
    Message {
        id,
        channel_id: TEXT,
        author_id: STELLA,
        content: content.into(),
        reply_to: None,
        created_at: id * 1000,
        edited_at: None,
        pictures: pictures.to_vec(),
    }
}

/// The server takes every request and never answers. Without one, asking for a
/// picture fails, on Linux at once and on Windows after 2 s.
fn open(cx: &mut TestAppContext) -> (Window, &mut VisualTestContext) {
    static SILENT: LazyLock<TcpListener> =
        LazyLock::new(|| TcpListener::bind("127.0.0.1:0").unwrap());
    let server = format!("http://{}", SILENT.local_addr().unwrap());
    let (window, cx) = Window::start_with(&server, Some(user(ME, "me")), cx);
    window.sign_in(cx);
    (window, cx)
}

impl Window {
    fn has_messages(&self, cx: &mut VisualTestContext, messages: Vec<Message>) {
        self.update(cx, |view, _| {
            view.chat.latest_loaded(TEXT, messages, 50);
            view.sync_rows();
        });
    }

    /// As if the server had just sent this file.
    fn receives(&self, cx: &mut VisualTestContext, id: &str, copy: Copy, content: Vec<u8>) {
        let key = (id.to_owned(), copy);
        self.update(cx, |view, _| view.pictures.put(key, content.into()));
    }

    fn sees(&self, cx: &mut VisualTestContext, id: &str) -> bool {
        self.view.read_with(cx, |v, _| v.pictures.is_drawn(id))
    }

    fn paste(&self, cx: &mut VisualTestContext, content: Vec<u8>) {
        let image = gpui::Image::from_bytes(ImageFormat::Png, content);
        cx.write_to_clipboard(ClipboardItem::new_image(&image));
        cx.simulate_keystrokes("ctrl-v");
        cx.run_until_parked();
    }

    fn written(&self, cx: &mut VisualTestContext) -> String {
        let read = |v: &ChatView, cx: &gpui::App| v.composer.read(cx).value().to_string();
        self.view.read_with(cx, read)
    }

    /// The messages that aren't sent yet, and why.
    fn waiting(&self, cx: &mut VisualTestContext) -> Vec<(String, Option<String>)> {
        self.view.read_with(cx, |v, _| {
            let log = v.chat.log(TEXT).unwrap();
            let waiting = log.pending.iter();
            waiting
                .map(|p| (p.nonce.clone(), p.error.clone()))
                .collect()
        })
    }
}

#[gpui::test]
fn pictures_have_their_place_before_they_are_there(cx: &mut TestAppContext) {
    let (window, cx) = open(cx);
    let pictures = [picture("wide", 1920, 1080), picture("small", 60, 40)];
    let several: Vec<_> = ["a", "b", "c"].map(|id| picture(id, 1080, 1920)).to_vec();
    window.has_messages(
        cx,
        vec![
            message(1, "look", &pictures[..1]),
            message(2, "", &pictures[1..]),
            message(3, "", &several),
            message(4, "below", &[]),
        ],
    );
    for (watching, wide, narrow) in [(false, 440., 1180.), (true, 260., 1920.)] {
        if watching {
            window.watch_stella(cx);
        }
        resize(cx, narrow, 1000.);
        let before = place(cx, "picture-wide");
        assert_eq!(f32::from(before.size.width), wide);
        assert!((f32::from(before.size.height) - wide * 9. / 16.).abs() < 1.);
        assert!(before.top() >= place(cx, "text-1").bottom());
        // Small ones aren't blown up.
        assert_eq!(place(cx, "picture-small").size, size(px(60.), px(40.)));
        // Several are next to each other.
        let (a, b, c) = (
            place(cx, "picture-a"),
            place(cx, "picture-b"),
            place(cx, "picture-c"),
        );
        assert_eq!(a.top(), b.top());
        assert!(b.left() >= a.right() && b.right() <= px(narrow));
        assert!(c.left() > b.left() || c.top() >= a.bottom());
        let below = place(cx, "text-4");
        assert!(below.top() >= c.bottom());

        window.receives(cx, "wide", Copy::Small, png(800, 450));
        assert!(window.sees(cx, "wide") && !window.sees(cx, "small"));
        assert_eq!(place(cx, "picture-wide"), before);
        assert_eq!(place(cx, "text-4"), below, "the text jumped");
    }
}

#[gpui::test]
fn a_picture_from_the_clipboard_goes_with_the_message(cx: &mut TestAppContext) {
    let (window, cx) = open(cx);
    cx.simulate_input("look at");
    window.paste(cx, png(300, 200));
    assert!(shown(cx, "chosen-0"));
    assert_eq!(window.written(cx), "look at");
    // Text is still pasted as text.
    cx.write_to_clipboard(ClipboardItem::new_string(" this".into()));
    cx.simulate_keystrokes("ctrl-v");
    assert_eq!(window.written(cx), "look at this");

    window.paste(cx, png(30, 20));
    assert!(shown(cx, "chosen-1"));
    let (composer, tile) = (place(cx, "composer"), place(cx, "chosen-1"));
    assert!(tile.top() > composer.top() && tile.bottom() < composer.bottom());
    click(cx, "take-out-0");
    assert!(shown(cx, "chosen-0") && !shown(cx, "chosen-1"));

    cx.simulate_keystrokes("enter");
    assert!(!shown(cx, "chosen-pictures"));
    assert_eq!(window.written(cx), "");
    window.view.read_with(cx, |view, _| {
        let log = view.chat.log(TEXT).unwrap();
        assert_eq!(log.pending.len(), 1);
        assert_eq!(log.pending[0].content, "look at this");
        assert_eq!(view.percent_of(&log.pending[0].nonce), Some(0));
    });
}

#[gpui::test]
fn a_message_can_have_only_so_many_pictures(cx: &mut TestAppContext) {
    let (window, cx) = open(cx);
    // They fit into the smallest window, with a call above.
    window.update(cx, |view, _| view.connection = Connection::Online);
    resize(cx, 760., 480.);
    for _ in 0..PICTURES_PER_MESSAGE + 2 {
        window.paste(cx, png(30, 20));
    }
    let (composer, last) = (place(cx, "composer"), place(cx, "chosen-9"));
    assert!(composer.right() <= px(760.), "{composer:?}");
    assert!(composer.bottom() <= px(480.), "{composer:?}");
    // The one that came last is in sight.
    assert!(last.right() <= composer.right(), "{last:?}");
    assert!(last.left() > composer.left(), "{last:?}");

    let last = format!("chosen-{}", PICTURES_PER_MESSAGE - 1);
    assert!(shown(cx, last.leak()));
    let over = format!("chosen-{PICTURES_PER_MESSAGE}");
    assert!(!shown(cx, over.leak()));
}

#[gpui::test]
fn files_that_are_no_pictures_are_left_out(cx: &mut TestAppContext) {
    let (window, cx) = open(cx);
    let folder = tempfile::tempdir().unwrap();
    let (good, bad) = (folder.path().join("a.png"), folder.path().join("b.png"));
    std::fs::write(&good, png(30, 20)).unwrap();
    std::fs::write(&bad, "shopping list").unwrap();
    let (view, files) = (window.view.clone(), vec![bad, good]);
    cx.update(|window, cx| {
        view.update(cx, |view, cx| view.add_files(files, window, cx));
    });
    cx.run_until_parked();
    assert!(shown(cx, "chosen-0") && !shown(cx, "chosen-1"));
}

#[gpui::test]
fn dragged_files_are_told_where_to_go(cx: &mut TestAppContext) {
    let (_window, cx) = open(cx);
    assert!(!shown(cx, "drop-here"));
    let position = point(px(700.), px(400.));
    let paths = ExternalPaths::default();
    cx.simulate_event(FileDropEvent::Entered { position, paths });
    cx.simulate_event(FileDropEvent::Pending { position });
    assert!(cx.debug_bounds("drop-here").is_some());
    cx.simulate_event(FileDropEvent::Submit { position });
    assert!(!shown(cx, "drop-here"));
}

#[gpui::test]
fn what_isnt_sent_can_be_tried_again_or_dropped(cx: &mut TestAppContext) {
    let (window, cx) = open(cx);
    window.paste(cx, png(300, 200));
    cx.simulate_keystrokes("enter");
    let waiting = window.waiting(cx);
    let [(nonce, None)] = waiting.as_slice() else {
        panic!("{waiting:?}");
    };
    assert!(shown(cx, "cancel") && !shown(cx, "try-again"));

    let failed = |cx: &mut VisualTestContext| {
        window.update(cx, |view, _| {
            let why = Err("no connection".to_owned());
            view.chat.send_finished(TEXT, nonce, why);
        });
    };
    failed(cx);
    assert!(shown(cx, "try-again") && shown(cx, "dismiss"));
    click(cx, "try-again");
    assert_eq!(window.waiting(cx), waiting);
    failed(cx);
    click(cx, "dismiss");
    assert_eq!(window.waiting(cx), []);
}

/// What we've sent ourselves needn't come back from the server.
#[gpui::test]
fn own_pictures_are_there_at_once(cx: &mut TestAppContext) {
    let (window, cx) = open(cx);
    window.has_messages(cx, vec![]);
    window.paste(cx, png(300, 200));
    cx.simulate_keystrokes("enter");
    let nonce = window.waiting(cx)[0].0.clone();
    let mut sent = message(1, "", &[picture("mine", 300, 200)]);
    sent.author_id = ME;
    let nonce = Some(nonce);
    window.event(
        cx,
        ServerEvent::MessageCreated {
            message: sent,
            nonce,
        },
    );
    window.update(cx, |view, _| view.sync_rows());
    assert_eq!(window.waiting(cx), []);
    assert!(shown(cx, "picture-mine") && window.sees(cx, "mine"));
    let in_memory = window.view.read_with(cx, |v, _| v.pictures.in_memory());
    assert_eq!(in_memory, (1, 1, 0));
}

#[gpui::test]
fn a_click_shows_a_picture_large(cx: &mut TestAppContext) {
    let (window, cx) = open(cx);
    let pictures = [picture("one", 4000, 1000), picture("two", 50, 40)];
    window.has_messages(cx, vec![message(1, "", &pictures)]);
    click(cx, "picture-one");
    assert!(shown(cx, "viewer"));
    // As wide as there's room; what belongs to it is below.
    let (large, controls) = (place(cx, "large-picture"), place(cx, "picture-controls"));
    assert_eq!(f32::from(large.size.width), 1180. - 2. * 76.);
    assert!(controls.top() >= large.bottom());
    assert!(!shown(cx, "previous-picture"));

    cx.simulate_keystrokes("right");
    assert!(shown(cx, "previous-picture") && !shown(cx, "next-picture"));
    // In the size it has on this screen, where a pixel is half as large.
    assert_eq!(place(cx, "large-picture").size, size(px(25.), px(20.)));
    cx.simulate_keystrokes("right");
    click(cx, "previous-picture");
    assert!(shown(cx, "next-picture"), "a click there closed it");

    cx.simulate_keystrokes("escape");
    assert!(!shown(cx, "viewer"));
    cx.simulate_input("nice");
    assert_eq!(window.written(cx), "nice", "nobody has the keyboard");

    // Next to the picture, or with the button.
    click(cx, "picture-two");
    cx.simulate_click(point(px(200.), px(300.)), Modifiers::default());
    assert!(!shown(cx, "viewer"));
    click(cx, "picture-two");
    click(cx, "close-picture");
    assert!(!shown(cx, "viewer"));

    // It goes with its message.
    click(cx, "picture-two");
    let (channel_id, message_id) = (TEXT, 1);
    window.event(
        cx,
        ServerEvent::MessageDeleted {
            channel_id,
            message_id,
        },
    );
    assert!(!shown(cx, "viewer"));
}

#[gpui::test]
fn a_copied_picture_can_be_pasted(cx: &mut TestAppContext) {
    let (window, cx) = open(cx);
    window.has_messages(cx, vec![message(1, "", &[picture("one", 30, 20)])]);
    window.receives(cx, "one", Copy::Whole, png(30, 20));
    click(cx, "picture-one");
    for with_keys in [false, true] {
        cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
        if with_keys {
            cx.simulate_keystrokes("secondary-c");
        } else {
            click(cx, "copy-picture");
        }
        let copied = |cx: &VisualTestContext| {
            let entries = cx.read_from_clipboard().unwrap().into_entries();
            entries
                .into_iter()
                .any(|e| matches!(e, ClipboardEntry::Image(_)))
        };
        // The file goes through Tokio, whose threads are real.
        let end = Instant::now() + Duration::from_secs(5);
        while !copied(cx) {
            assert!(Instant::now() < end, "nothing was copied");
            std::thread::sleep(Duration::from_millis(5));
            cx.run_until_parked();
        }
    }
    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes("ctrl-v");
    cx.run_until_parked();
    assert!(shown(cx, "chosen-0"));
}

/// How many pictures an animation shows in half a second.
fn moments(window: &Window, cx: &mut VisualTestContext, large: bool) -> usize {
    moments_in_time(window, cx, large).0
}

/// And how long that really took: a busy computer may stop in between.
fn moments_in_time(window: &Window, cx: &mut VisualTestContext, large: bool) -> (usize, Duration) {
    let mut seen: Vec<usize> = Vec::new();
    let start = Instant::now();
    let mut clock = Duration::ZERO;
    while clock < Duration::from_millis(500) {
        // Its pictures are made on a real thread, so the time is real, too.
        std::thread::sleep(Duration::from_millis(5));
        let passed = start.elapsed();
        cx.executor().advance_clock(passed - clock);
        clock = passed;
        cx.run_until_parked();
        let now = window
            .view
            .read_with(cx, |v, _| v.pictures.shows_now("gif", large));
        if let Some(now) = now
            && seen.last() != Some(&now)
        {
            seen.push(now);
        }
    }
    (seen.len(), clock)
}

/// Whether it moves; on a busy computer that takes longer to see.
fn moves(window: &Window, cx: &mut VisualTestContext, large: bool) -> bool {
    (0..10).any(|_| moments(window, cx, large) > 2)
}

#[gpui::test]
fn animations_move_only_while_they_are_seen(cx: &mut TestAppContext) {
    let (window, cx) = open(cx);
    let mut messages = vec![message(1, "", &[moving("gif")])];
    messages.extend((2..40).map(|id| message(id, "later", &[])));
    window.has_messages(cx, messages[..1].to_vec());
    window.receives(cx, "gif", Copy::Whole, gif(12));
    assert!(moves(&window, cx, false));
    let (running, time) = moments_in_time(&window, cx, false);
    let most = time.as_millis() / 50 + 1;
    assert!(
        running as u128 <= most,
        "{running} pictures in {time:?}, 50 ms each"
    );

    // Another program is in front.
    cx.deactivate_window();
    let behind = moments(&window, cx, false);
    assert!(behind <= 2, "{behind} pictures in the background");
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    assert!(moves(&window, cx, false), "it stays still afterwards");

    // Behind the large one.
    click(cx, "picture-gif");
    assert!(moves(&window, cx, true));
    let covered = moments(&window, cx, false);
    assert!(covered <= 2, "{covered} pictures under the large one");
    cx.simulate_keystrokes("escape");
    assert!(!shown(cx, "viewer"));
    assert!(moves(&window, cx, false), "it stays still after that");

    // Scrolled away, and after a moment out of memory.
    window.has_messages(cx, messages);
    let away = moments(&window, cx, false);
    assert!(away <= 2, "{away} pictures out of sight");
    let later = Instant::now() + Duration::from_secs(5);
    window.update(cx, |view, _| {
        view.pictures.tidy(later);
    });
    let in_memory = window.view.read_with(cx, |v, _| v.pictures.in_memory());
    assert_eq!(in_memory, (1, 0, 0));
}

#[gpui::test]
fn a_damaged_picture_says_so(cx: &mut TestAppContext) {
    let (window, cx) = open(cx);
    let pictures = [picture("bad", 300, 200), moving("gif")];
    window.has_messages(cx, vec![message(1, "", &pictures)]);
    let mut half = png(300, 200);
    half.truncate(200);
    window.receives(cx, "bad", Copy::Small, half);
    window.receives(cx, "gif", Copy::Whole, b"GIF89a".to_vec());
    moments(&window, cx, false);
    assert!(shown(cx, "failed-bad") && shown(cx, "failed-gif"));
    // Nothing to see large.
    click(cx, "picture-bad");
    assert!(!shown(cx, "viewer"));
}

/// Scrolling through a long channel doesn't fill the memory.
#[gpui::test]
fn only_so_many_files_stay_in_memory(cx: &mut TestAppContext) {
    let (window, cx) = open(cx);
    let large: Arc<[u8]> = vec![0; 10 * 1024 * 1024].into();
    window.update(cx, |view, _| {
        for n in 0..8 {
            let key = (format!("p{n}"), Copy::Whole);
            view.pictures.put(key, large.clone());
        }
        view.pictures.tidy(Instant::now());
        assert_eq!(view.pictures.in_memory().0, 4);
    });
}
