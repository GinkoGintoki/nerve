//! Pictures in messages: choosing and sending them, showing them in the chat,
//! and one of them large.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, Bounds, Context, Corners, Div, Entity, ExternalPaths, FileDropEvent,
    FontWeight, InteractiveElement, IntoElement, ParentElement, PathPromptOptions, Pixels,
    RenderImage, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, canvas,
    div, px, relative,
};
use gpui_component::notification::Notification;
use image::RgbaImage;
use image::imageops;
use nerve_app::client::Copy;
use nerve_app::clipboard::Found;
use nerve_app::outgoing::{Delivered, Outgoing};
use nerve_app::pictures::{self, Moment, Prepared, fit};
use nerve_proto::{ChannelId, Message, PICTURES_PER_MESSAGE, Picture, PictureId};

use super::super::art::icon;
use super::super::widgets::{Look, accent, round_button, strip, text_button};
use super::super::{frame, on_tokio, palette};
use super::ChatView;

/// The most space a picture takes in the chat, and one next to a stream.
const LARGEST: (f32, f32) = (440., 330.);
const LARGEST_NARROW: (f32, f32) = (260., 260.);
const GAP: f32 = 6.;
/// Chosen pictures, over the message field; and in a window that is so low
/// that there would be no room for them under a call.
const TILE: f32 = 84.;
const TILE_LOW: f32 = 48.;
const LOW: f32 = 600.;

/// Files that came from the server stay in memory up to so many bytes, so that
/// scrolling back costs nothing.
const MOST_PACKED: usize = 48 * 1024 * 1024;
/// Without being drawn, pictures are given up after this long; they're made
/// again from their files.
const STILLS_STAY: Duration = Duration::from_secs(20);
const MOVING_STAY: Duration = Duration::from_secs(4);
/// All animations change at the same moments, 30 times a second: each change
/// draws the window anew.
const BEAT: Duration = Duration::from_nanos(1_000_000_000 / 30);

pub(super) type Key = (PictureId, Copy);

const DAMAGED: &str = "The picture is damaged";
const NOT_LOADED: &str = "Couldn't load. Click to try again";

/// Where a picture is drawn: the same animation can be in the chat and, over
/// it, large.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Spot {
    id: PictureId,
    large: bool,
    moves: bool,
}

impl Spot {
    fn of(picture: &Picture, large: bool) -> Self {
        Self {
            id: picture.id.clone(),
            large,
            moves: picture.moves,
        }
    }

    /// The file it's made from. An animation has only one.
    fn key(&self) -> Key {
        let whole = self.large || self.moves;
        let copy = if whole { Copy::Whole } else { Copy::Small };
        (self.id.clone(), copy)
    }
}

/// A picture's file, as the server has it.
enum Packed {
    Coming,
    Failed(&'static str),
    Here { content: Arc<[u8]>, used: Instant },
}

/// Drawn for exactly the place it's in.
struct Still {
    image: Option<Arc<RenderImage>>,
    /// In screen pixels; `image` may still be of another size.
    size: (u32, u32),
    making: bool,
    used: Instant,
}

struct Moving {
    moments: Receiver<Moment>,
    size: (u32, u32),
    image: Option<Arc<RenderImage>>,
    /// When the next picture is due.
    due: Instant,
    /// Somebody waits for that already.
    waiting: bool,
    ended: bool,
    used: Instant,
}

/// Chosen for the next message.
struct Chosen {
    number: u64,
    /// None while it's made ready.
    ready: Option<(Arc<Prepared>, Arc<RenderImage>)>,
}

/// On its way to the server, or stuck.
struct Sending {
    message: Arc<Outgoing>,
    images: Vec<Arc<RenderImage>>,
    task: Option<tokio::task::AbortHandle>,
    percent: u64,
}

/// One picture of a message, large.
struct Viewing {
    pictures: Vec<Picture>,
    at: usize,
}

#[derive(Default)]
pub struct PicturesUi {
    packed: HashMap<Key, Packed>,
    stills: HashMap<Spot, Still>,
    moving: HashMap<Spot, Moving>,
    /// Not shown any more, but still on the graphics card.
    outdated: Vec<Arc<RenderImage>>,
    chosen: Vec<Chosen>,
    /// They're in one row, whatever their number.
    chosen_row: ScrollHandle,
    last_number: u64,
    /// Enter was pressed there while a picture was still made ready.
    send_when_ready: Option<ChannelId>,
    /// That there's no place for more.
    told_too_many: bool,
    sending: HashMap<String, Sending>,
    viewing: Option<Viewing>,
}

fn to_draw(picture: RgbaImage) -> Arc<RenderImage> {
    Arc::new(RenderImage::new(vec![image::Frame::new(picture)]))
}

/// The middle of it, as a square for the message field. Large enough for
/// screens with small pixels.
fn tile(picture: &RgbaImage) -> RgbaImage {
    let side = picture.width().min(picture.height());
    let (left, top) = ((picture.width() - side) / 2, (picture.height() - side) / 2);
    let middle = imageops::crop_imm(picture, left, top, side, side);
    let size = side.min(TILE as u32 * 3 / 2);
    imageops::resize(&*middle, size, size, imageops::FilterType::Triangle)
}

/// The next beat after `at`.
fn on_beat(at: Instant) -> Instant {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    let beats = at.saturating_duration_since(*START).as_nanos() / BEAT.as_nanos() + 1;
    *START + BEAT * beats as u32
}

fn megabytes(bytes: u64) -> String {
    match bytes {
        ..1_000_000 => format!("{} KB", bytes.div_ceil(1000)),
        _ => format!("{:.1} MB", bytes as f64 / 1e6),
    }
}

impl PicturesUi {
    /// Whether the next message has any.
    pub(super) fn any_chosen(&self) -> bool {
        !self.chosen.is_empty()
    }

    pub(super) fn put(&mut self, key: Key, content: Arc<[u8]>) {
        let used = Instant::now();
        self.packed.insert(key, Packed::Here { content, used });
    }

    /// Give up what hasn't been on screen for a while. Whether anything was.
    pub(super) fn tidy(&mut self, now: Instant) -> bool {
        let before = self.outdated.len();
        let outdated = &mut self.outdated;
        self.stills.retain(|_, still| {
            let keep = still.making || now.duration_since(still.used) < STILLS_STAY;
            if !keep {
                outdated.extend(still.image.take());
            }
            keep
        });
        self.moving.retain(|_, moving| {
            let keep = now.duration_since(moving.used) < MOVING_STAY;
            if !keep {
                outdated.extend(moving.image.take());
            }
            keep
        });
        let size = |packed: &Packed| match packed {
            Packed::Here { content, .. } => content.len(),
            _ => 0,
        };
        let mut total: usize = self.packed.values().map(size).sum();
        if total > MOST_PACKED {
            let mut by_age: Vec<_> = self
                .packed
                .iter()
                .filter_map(|(key, packed)| match packed {
                    Packed::Here { content, used } => Some((*used, key.clone(), content.len())),
                    _ => None,
                })
                .collect();
            by_age.sort_unstable_by_key(|(used, ..)| *used);
            for (_, key, size) in by_age {
                if total <= MOST_PACKED {
                    break;
                }
                // It would be fetched again at once.
                let mut shown = self.stills.keys().chain(self.moving.keys());
                if !shown.any(|spot| spot.key() == key) {
                    self.packed.remove(&key);
                    total -= size;
                }
            }
        }
        self.outdated.len() > before
    }

    /// Off the graphics card with what isn't shown any more.
    pub(super) fn drop_outdated(&mut self, window: &mut Window) {
        for image in self.outdated.drain(..) {
            let _ = window.drop_image(image);
        }
    }

    /// After a reconnect, what failed before deserves another try.
    pub(super) fn retry(&mut self) {
        self.packed.retain(|_, p| !matches!(p, Packed::Failed(_)));
    }

    #[cfg(test)]
    pub(super) fn in_memory(&self) -> (usize, usize, usize) {
        let here = |p: &&Packed| matches!(p, Packed::Here { .. });
        let packed = self.packed.values().filter(here).count();
        (packed, self.stills.len(), self.moving.len())
    }

    #[cfg(test)]
    pub(super) fn is_drawn(&self, id: &str) -> bool {
        let still = self
            .stills
            .iter()
            .any(|(k, s)| k.id == id && s.image.is_some());
        still
            || self
                .moving
                .iter()
                .any(|(k, m)| k.id == id && m.image.is_some())
    }

    /// Which picture of an animation is shown.
    #[cfg(test)]
    pub(super) fn shows_now(&self, id: &str, large: bool) -> Option<usize> {
        let (_, moving) = self
            .moving
            .iter()
            .find(|(spot, _)| spot.id == id && spot.large == large)?;
        moving.image.as_ref().map(|image| image.id.0)
    }
}

// ── Choosing ────────────────────────────────────────────────────────────

impl ChatView {
    pub(super) fn choose_pictures(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Add".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let files = match chosen.await {
                Ok(Ok(files)) => files.unwrap_or_default(),
                Ok(Err(err)) => {
                    let text = format!("Can't show your files: {err:#}");
                    let _ = this.update(cx, |this, cx| this.notify_error(text, cx));
                    return;
                }
                Err(_) => return,
            };
            let _ = this.update_in(cx, |this, window, cx| this.add_files(files, window, cx));
        })
        .detach();
    }

    pub(super) fn add_files(
        &mut self,
        files: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for file in files {
            self.add_picture(move || Prepared::from_file(&file), window, cx);
        }
    }

    /// Take what another program has copied. Text isn't for us.
    pub(super) fn paste_pictures(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match copied(cx) {
            None => false,
            Some(Found::Files(files)) => {
                self.add_files(files, window, cx);
                true
            }
            Some(found) => {
                self.add_picture(move || Prepared::from_clipboard(found), window, cx);
                true
            }
        }
    }

    /// Make it ready in the background, and show it over the message field.
    fn add_picture(
        &mut self,
        prepare: impl FnOnce() -> anyhow::Result<Prepared> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.current.is_none() {
            return;
        }
        if self.pictures.chosen.len() == PICTURES_PER_MESSAGE {
            let text = format!("A message can have at most {PICTURES_PER_MESSAGE} pictures");
            // Once is enough for a whole folder of them.
            if !std::mem::replace(&mut self.pictures.told_too_many, true) {
                self.notify_error(text, cx);
            }
            return;
        }
        self.write_on(window, cx);
        self.pictures.last_number += 1;
        let number = self.pictures.last_number;
        let ready = None;
        let chosen = &mut self.pictures.chosen;
        self.pictures.chosen_row.scroll_to_item(chosen.len());
        chosen.push(Chosen { number, ready });
        let prepared = cx.background_executor().spawn(async move {
            let prepared = prepare()?;
            let tile = pictures::blue_first(tile(&prepared.preview));
            anyhow::Ok((Arc::new(prepared), to_draw(tile)))
        });
        cx.spawn_in(window, async move |this, cx| {
            let prepared = prepared.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let chosen = &mut this.pictures.chosen;
                let Some(at) = chosen.iter().position(|c| c.number == number) else {
                    return; // taken out meanwhile
                };
                match prepared {
                    Ok(ready) => chosen[at].ready = Some(ready),
                    Err(err) => {
                        chosen.remove(at);
                        // Better look at what's left before it goes.
                        this.pictures.send_when_ready = None;
                        this.notify_error(err.to_string(), cx);
                    }
                }
                let all = this.pictures.chosen.iter().all(|c| c.ready.is_some());
                if all
                    && let Some(channel) = this.pictures.send_when_ready.take()
                    && this.current == Some(channel)
                {
                    this.send(window, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn take_out(&mut self, number: u64, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = &mut self.pictures.chosen;
        if let Some(at) = chosen.iter().position(|c| c.number == number) {
            let image = chosen.remove(at).ready.map(|(_, image)| image);
            self.pictures.outdated.extend(image);
            self.pictures.told_too_many = false;
        }
        self.write_on(window, cx);
        cx.notify();
    }

    /// Over the message field: what the next message has besides text.
    pub(super) fn render_chosen(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        if self.pictures.chosen.is_empty() {
            return None;
        }
        let low = window.viewport_size().height < px(LOW);
        let size = if low { TILE_LOW } else { TILE };
        let tiles = self.pictures.chosen.iter().enumerate().map(|(at, chosen)| {
            let number = chosen.number;
            let inside = match &chosen.ready {
                Some((_, image)) => drawing(image.clone(), 12.).into_any_element(),
                None => icon("loader", 22.)
                    .text_color(palette::muted())
                    .into_any_element(),
            };
            div()
                .debug_selector(move || format!("chosen-{at}"))
                .relative()
                .flex_none()
                .size(px(size))
                .rounded(px(12.))
                .bg(palette::chosen())
                .flex()
                .items_center()
                .justify_center()
                .child(inside)
                .child(
                    div()
                        .id(("take-out", number))
                        .debug_selector(move || format!("take-out-{at}"))
                        .absolute()
                        .top(px(3.))
                        .right(px(3.))
                        .size(px(if low { 20. } else { 24. }))
                        .rounded_full()
                        .bg(palette::disc())
                        .text_color(gpui::white())
                        .hover(|d| d.bg(palette::leave()))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon("close", 12.))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.take_out(number, window, cx);
                        })),
                )
        });
        Some(
            div()
                .id("chosen-pictures")
                .debug_selector(|| "chosen-pictures".into())
                .w_full()
                .overflow_x_scroll()
                .track_scroll(&self.pictures.chosen_row)
                .px(px(6.))
                .pt(px(4.))
                .pb(px(8.))
                .flex()
                .gap(px(8.))
                .children(tiles),
        )
    }

    /// Over the whole window while files are dragged there, to take them.
    pub(super) fn render_drop_here(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        // GPUI draws nothing by itself when the files leave the window again.
        let when_they_leave = canvas(
            |_, _, _| (),
            |_, _, window, _| {
                window.on_mouse_event(|_: &FileDropEvent, _, window, _| window.refresh());
            },
        );
        div()
            .absolute()
            .inset_0()
            .p(px(14.))
            .invisible()
            .drag_over::<ExternalPaths>(|d, _, _, _| d.visible())
            .on_drop(cx.listener(|this, files: &ExternalPaths, window, cx| {
                this.add_files(files.paths().to_vec(), window, cx);
            }))
            .child(when_they_leave.absolute().size_0())
            .child(
                div()
                    .debug_selector(|| "drop-here".into())
                    .size_full()
                    .rounded(px(22.))
                    .border_2()
                    .border_color(palette::accent())
                    .bg(palette::night().opacity(0.85))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(12.))
                    .text_color(palette::accent())
                    .text_size(px(20.))
                    .font_weight(FontWeight::EXTRA_BOLD)
                    .child(icon("picture", 44.))
                    .child("Drop pictures here"),
            )
    }
}

fn copied(cx: &mut Context<ChatView>) -> Option<Found> {
    // Window tests have a clipboard of their own.
    #[cfg(all(windows, not(test)))]
    {
        let _ = cx;
        nerve_app::clipboard::read()
    }
    #[cfg(any(not(windows), test))]
    {
        let copied = cx.read_from_clipboard()?;
        copied.into_entries().find_map(|entry| match entry {
            gpui::ClipboardEntry::Image(image) => Some(Found::Picture(image.bytes)),
            _ => None,
        })
    }
}

// ── Sending ─────────────────────────────────────────────────────────────

impl ChatView {
    /// The chosen pictures, now part of a message. `None` if some aren't
    /// ready: then it's sent as soon as they are.
    pub(super) fn take_chosen(&mut self) -> Option<Vec<Arc<Prepared>>> {
        if self.pictures.chosen.iter().any(|c| c.ready.is_none()) {
            self.pictures.send_when_ready = self.current;
            return None;
        }
        self.pictures.told_too_many = false;
        let chosen = std::mem::take(&mut self.pictures.chosen);
        let ready = chosen.into_iter().filter_map(|c| c.ready);
        let (prepared, tiles): (Vec<_>, Vec<_>) = ready.unzip();
        self.pictures.outdated.extend(tiles);
        Some(prepared)
    }

    /// `message` is in the list already, as one that isn't sent yet.
    pub(super) fn start_sending(&mut self, message: Outgoing, cx: &mut Context<Self>) {
        let nonce = message.nonce.clone();
        let preview = |p: &Arc<Prepared>| to_draw(pictures::blue_first(p.preview.clone()));
        let sending = Sending {
            images: message.pictures.iter().map(preview).collect(),
            message: Arc::new(message),
            task: None,
            percent: 0,
        };
        self.pictures.sending.insert(nonce.clone(), sending);
        self.deliver(nonce, cx);
    }

    fn deliver(&mut self, nonce: String, cx: &mut Context<Self>) {
        let gently = self.sharing();
        let Some(sending) = self.pictures.sending.get_mut(&nonce) else {
            return;
        };
        let message = sending.message.clone();
        message.progress.go_gently(gently);
        let runtime = &cx.global::<super::super::Globals>().runtime;
        let (api, same) = (self.api.clone(), message.clone());
        let task = runtime.spawn(async move { same.deliver(&api).await });
        sending.task = Some(task.abort_handle());
        if message.size() > 0 {
            self.show_progress(nonce.clone(), message.clone(), cx);
        }
        cx.spawn(async move |this, cx| {
            // It fails only if it was called off.
            let Ok(result) = task.await else { return };
            let _ = this.update(cx, |this, cx| {
                let channel = message.channel;
                if let Some(sending) = this.pictures.sending.get_mut(&nonce) {
                    sending.task = None;
                }
                match result {
                    Ok(Delivered::Now(sent)) => {
                        this.has_arrived(&nonce, Some(&sent));
                        this.chat.send_finished(channel, &nonce, Ok(sent));
                    }
                    Ok(Delivered::Before) => {
                        this.has_arrived(&nonce, None);
                        this.chat.dismiss_pending(channel, &nonce);
                        this.load_latest(channel, cx);
                    }
                    Err(err) => {
                        let why = Err(err.to_string());
                        this.chat.send_finished(channel, &nonce, why);
                    }
                }
                if this.current == Some(channel) {
                    this.sync_rows();
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn show_progress(&self, nonce: String, message: Arc<Outgoing>, cx: &mut Context<Self>) {
        let before = message.progress.sent();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let goes_on = this.update(cx, |this, cx| {
                    let gently = this.sharing();
                    let sending = this.pictures.sending.get_mut(&nonce);
                    let Some(sending) = sending.filter(|s| s.task.is_some()) else {
                        return false;
                    };
                    message.progress.go_gently(gently);
                    // A second try doesn't send again what's there already.
                    let sent = message.progress.sent() - before;
                    let percent = (sent * 100 / message.size().max(1)).min(100);
                    if std::mem::replace(&mut sending.percent, percent) != percent {
                        cx.notify();
                    }
                    true
                });
                if !goes_on.unwrap_or(false) {
                    return;
                }
            }
        })
        .detach();
    }

    /// A message of ours is on the server. Its pictures needn't come back
    /// from there: we have them.
    pub(super) fn has_arrived(&mut self, nonce: &str, sent: Option<&Message>) {
        let Some(sending) = self.pictures.sending.remove(nonce) else {
            return;
        };
        let theirs = sent.map(|m| m.pictures.as_slice()).unwrap_or_default();
        let ours = &sending.message.pictures;
        if theirs.len() != ours.len() {
            self.pictures.outdated.extend(sending.images);
            return;
        }
        for ((picture, ours), image) in theirs.iter().zip(ours).zip(sending.images) {
            let spot = Spot::of(picture, false);
            let content = match &ours.small {
                Some(small) => small.clone(),
                None => ours.content.clone(),
            };
            self.pictures.put(spot.key(), content);
            if picture.moves {
                self.pictures.outdated.push(image);
                continue;
            }
            // No empty place until it's drawn in the right size.
            let still = Still {
                image: Some(image),
                size: (0, 0),
                making: false,
                used: Instant::now(),
            };
            self.pictures.stills.insert(spot, still);
        }
    }

    /// Once more, after it failed.
    pub(super) fn try_again(&mut self, channel: ChannelId, nonce: String, cx: &mut Context<Self>) {
        self.chat.retry_pending(channel, &nonce);
        self.deliver(nonce, cx);
        cx.notify();
    }

    /// Don't send it after all.
    pub(super) fn call_off(&mut self, channel: ChannelId, nonce: &str, cx: &mut Context<Self>) {
        if let Some(sending) = self.pictures.sending.remove(nonce) {
            if let Some(task) = sending.task {
                task.abort();
            }
            self.pictures.outdated.extend(sending.images);
            let api = self.api.clone();
            let runtime = &cx.global::<super::super::Globals>().runtime;
            runtime.spawn(async move { sending.message.take_back(&api).await });
        }
        self.chat.dismiss_pending(channel, nonce);
        self.sync_rows();
        cx.notify();
    }

    /// The pictures of a message that isn't sent yet, and how far it is.
    pub(super) fn render_sending(&self, nonce: &str, narrow: bool) -> Option<Div> {
        let sending = self.pictures.sending.get(nonce)?;
        if sending.images.is_empty() {
            return None;
        }
        let ours = &sending.message.pictures;
        let sizes = ours.iter().map(|p| (p.width, p.height));
        let boxes = sizes.zip(&sending.images).map(|((width, height), image)| {
            let (width, height) = place(width, height, ours.len(), narrow);
            div()
                .w(px(width))
                .h(px(height))
                .opacity(0.5)
                .child(drawing(image.clone(), 12.))
        });
        Some(gallery(narrow).children(boxes))
    }

    /// How much of it is on the server, while it's on its way.
    pub(super) fn percent_of(&self, nonce: &str) -> Option<u64> {
        let sending = self.pictures.sending.get(nonce)?;
        (sending.message.size() > 0).then_some(sending.percent)
    }
}

/// How far an upload is, as a line.
pub(super) fn progress_line(percent: u64) -> Div {
    div()
        .w(px(180.))
        .h(px(4.))
        .rounded_full()
        .bg(palette::chosen())
        .child(
            div()
                .h_full()
                .w(relative(percent as f32 / 100.))
                .rounded_full()
                .bg(palette::accent()),
        )
}

// ── In the chat ─────────────────────────────────────────────────────────

/// How large a picture is in the chat, one of `count` in a message.
fn place(width: u32, height: u32, count: usize, narrow: bool) -> (f32, f32) {
    let (mut most_width, mut most_height) = if narrow { LARGEST_NARROW } else { LARGEST };
    if count > 1 {
        most_width = (most_width - GAP) / 2.;
        most_height /= 2.;
    }
    let (width, height) = fit(width, height, most_width as u32, most_height as u32);
    // One can still click on a very thin one.
    (width.max(24) as f32, height.max(24) as f32)
}

fn gallery(narrow: bool) -> Div {
    let width = if narrow { LARGEST_NARROW } else { LARGEST }.0;
    div()
        .py(px(4.))
        .max_w(px(width))
        .flex()
        .flex_wrap()
        .gap(px(GAP))
}

/// Fills the element around it with a picture in its own shape.
fn drawing(image: Arc<RenderImage>, round: f32) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |space, _, window, _| {
            let _ = window.paint_image(space, Corners::all(px(round)), image, 0, false);
        },
    )
    .size_full()
}

impl ChatView {
    /// The pictures of a message.
    pub(super) fn render_pictures(
        &mut self,
        pictures: &[Picture],
        narrow: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if pictures.is_empty() {
            return None;
        }
        let mut boxes = Vec::new();
        for (at, picture) in pictures.iter().enumerate() {
            let (width, height) = place(picture.width, picture.height, pictures.len(), narrow);
            let spot = Spot::of(picture, false);
            let inside = self.render_picture(spot, width, height, 12., window, cx);
            let id = picture.id.clone();
            let failed = inside.as_ref().err().copied();
            let all = pictures.to_vec();
            let one = div()
                .id(SharedString::from(format!("picture-{id}")))
                .debug_selector(move || format!("picture-{id}"))
                .flex_none()
                .w(px(width))
                .h(px(height))
                .rounded(px(12.))
                .overflow_hidden()
                .bg(palette::field())
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .children(inside.ok())
                .children(failed.map(|why| {
                    div()
                        .debug_selector(|| format!("failed-{}", picture.id))
                        .text_size(px(13.))
                        .text_color(palette::muted())
                        .text_center()
                        .child(why)
                }))
                .on_click(cx.listener(move |this, _, window, cx| {
                    match failed {
                        None => this.view_picture(all.clone(), at, window, cx),
                        Some(NOT_LOADED) => {
                            this.pictures.retry();
                            cx.notify();
                        }
                        // The same file would come again.
                        Some(_) => {}
                    }
                }));
            boxes.push(one);
        }
        Some(gallery(narrow).children(boxes))
    }

    /// The picture in this size, or nothing in its place while it's on its
    /// way. Says why if it can't be had.
    fn render_picture(
        &mut self,
        spot: Spot,
        width: f32,
        height: f32,
        round: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Result<AnyElement, &'static str> {
        let scale = window.scale_factor();
        let size = |s: f32| ((s * scale).round() as u32).max(1);
        self.want(&spot, (size(width), size(height)), cx)?;
        let view = cx.entity();
        let drawn = canvas(
            |_, _, _| (),
            move |space, _, window, cx| {
                let corners = Corners::all(px(round));
                let image = if spot.moves {
                    paint_moving(&view, &spot, space, window, cx)
                } else {
                    let stills = &view.read(cx).pictures.stills;
                    stills.get(&spot).and_then(|s| s.image.clone())
                };
                if let Some(image) = image {
                    let _ = window.paint_image(space, corners, image, 0, false);
                }
            },
        );
        Ok(drawn.size_full().into_any_element())
    }

    /// Get it, unpack it, and keep it as long as it's asked for. Says why if
    /// that didn't work.
    fn want(
        &mut self,
        spot: &Spot,
        size: (u32, u32),
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        let now = Instant::now();
        let key = spot.key();
        let content = match self.pictures.packed.get_mut(&key) {
            None => {
                self.fetch(key, cx);
                return Ok(());
            }
            Some(Packed::Coming) => return Ok(()),
            Some(Packed::Failed(why)) => return Err(why),
            Some(Packed::Here { content, used }) => {
                *used = now;
                content.clone()
            }
        };
        if spot.moves {
            let known = self.pictures.moving.get(spot);
            if known.is_none_or(|m| m.size != size) {
                let old = self.pictures.moving.remove(spot);
                let moving = Moving {
                    moments: pictures::play(content, size.0, size.1),
                    size,
                    // Until the first one of the new size is there.
                    image: old.and_then(|m| m.image),
                    due: now,
                    waiting: false,
                    ended: false,
                    used: now,
                };
                self.pictures.moving.insert(spot.clone(), moving);
            }
            return Ok(());
        }
        let still = self.pictures.stills.entry(spot.clone()).or_insert(Still {
            image: None,
            size: (0, 0),
            making: false,
            used: now,
        });
        still.used = now;
        if still.size == size || still.making {
            return Ok(());
        }
        still.making = true;
        let made = cx
            .background_executor()
            .spawn(async move { pictures::unpack(&content, size.0, size.1) });
        let spot = spot.clone();
        cx.spawn(async move |this, cx| {
            let made = made.await;
            let _ = this.update(cx, |this, cx| {
                let Some(still) = this.pictures.stills.get_mut(&spot) else {
                    return;
                };
                still.making = false;
                still.size = size;
                match made {
                    Ok(picture) => {
                        let old = still.image.replace(to_draw(picture));
                        this.pictures.outdated.extend(old);
                    }
                    Err(err) => {
                        log::warn!("can't show a picture: {err:#}");
                        this.pictures.packed.insert(key, Packed::Failed(DAMAGED));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        Ok(())
    }

    fn fetch(&mut self, key: Key, cx: &mut Context<Self>) {
        self.pictures.packed.insert(key.clone(), Packed::Coming);
        let api = self.api.clone();
        let (id, copy) = key.clone();
        let content = on_tokio(cx, async move { api.picture(&id, copy).await });
        cx.spawn(async move |this, cx| {
            let content = content.await;
            let _ = this.update(cx, |this, cx| {
                match content {
                    Ok(content) => this.pictures.put(key, content.into()),
                    Err(err) => {
                        log::warn!("no picture: {err}");
                        // Unless it came another way meanwhile.
                        if let Some(packed @ Packed::Coming) = this.pictures.packed.get_mut(&key) {
                            *packed = Packed::Failed(NOT_LOADED);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// It's time for an animation's next picture.
    fn next_moment(&mut self, spot: &Spot, cx: &mut Context<Self>) -> Option<Duration> {
        let moving = self.pictures.moving.get_mut(spot)?;
        match moving.moments.try_recv() {
            Ok(moment) => {
                moving.waiting = false;
                let now = Instant::now();
                // Keep to its pace, unless it fell behind for long.
                let from = if now.duration_since(moving.due) < moment.lasts {
                    moving.due
                } else {
                    now
                };
                moving.due = from + moment.lasts;
                let old = moving.image.replace(to_draw(moment.picture));
                self.pictures.outdated.extend(old);
                cx.notify();
                None
            }
            // Not made yet.
            Err(TryRecvError::Empty) => Some(Duration::from_millis(5)),
            Err(TryRecvError::Disconnected) => {
                let key = spot.key();
                moving.ended = true;
                if moving.image.is_none() {
                    self.pictures.packed.insert(key, Packed::Failed(DAMAGED));
                    self.pictures.moving.remove(spot);
                }
                cx.notify();
                None
            }
        }
    }
}

/// What an animation shows now. If anyone can see it, its next picture comes
/// when it's due: it draws the window, which asks for the one after. So
/// nothing happens out of sight, or while the window is behind another.
fn paint_moving(
    view: &Entity<ChatView>,
    spot: &Spot,
    space: Bounds<Pixels>,
    window: &Window,
    cx: &mut App,
) -> Option<Arc<RenderImage>> {
    let seen = window.content_mask().bounds.intersects(&space);
    let active = window.is_window_active();
    view.update(cx, |this, cx| {
        // Behind a large one, nobody sees it.
        let covered = !spot.large && this.pictures.viewing.is_some();
        let moving = this.pictures.moving.get_mut(spot)?;
        moving.used = Instant::now();
        let image = moving.image.clone();
        let goes_on = active || image.is_none();
        if seen && !covered && goes_on && !moving.waiting && !moving.ended {
            moving.waiting = true;
            let mut pause = on_beat(moving.due).saturating_duration_since(Instant::now());
            let spot = spot.clone();
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(pause).await;
                    let next = this.update(cx, |this, cx| this.next_moment(&spot, cx));
                    match next {
                        Ok(Some(again)) => pause = again,
                        _ => return,
                    }
                }
            })
            .detach();
        }
        image
    })
}

// ── Large ───────────────────────────────────────────────────────────────

/// Around a large picture: the window's buttons above, ours below.
const VIEW_TOP: f32 = 56.;
const VIEW_BOTTOM: f32 = 84.;
const VIEW_SIDE: f32 = 76.;

impl ChatView {
    fn view_picture(
        &mut self,
        pictures: Vec<Picture>,
        at: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_panels();
        self.pictures.viewing = Some(Viewing { pictures, at });
        // The arrow keys are for the pictures now, not for the text.
        window.focus(&self.stream_focus);
        cx.notify();
    }

    pub(super) fn views_picture(&self) -> bool {
        self.pictures.viewing.is_some()
    }

    /// Whether there was one.
    pub(super) fn close_picture(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.pictures.viewing.take().is_none() {
            return false;
        }
        self.write_on(window, cx);
        cx.notify();
        true
    }

    /// The one after it in the same message, or the one before.
    pub(super) fn view_next(&mut self, by: isize, cx: &mut Context<Self>) {
        if let Some(viewing) = &mut self.pictures.viewing
            && let Some(at) = viewing.at.checked_add_signed(by)
            && at < viewing.pictures.len()
        {
            viewing.at = at;
            cx.notify();
        }
    }

    /// Its message is gone.
    pub(super) fn picture_deleted(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(viewing) = &self.pictures.viewing else {
            return;
        };
        let id = &viewing.pictures[viewing.at].id;
        let log = self.current.and_then(|c| self.chat.log(c));
        let there = log.is_some_and(|log| {
            let mut all = log.messages.iter().flat_map(|m| &m.pictures);
            !log.loaded || all.any(|p| p.id == *id)
        });
        if !there {
            self.close_picture(window, cx);
        }
    }

    pub(super) fn render_viewer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let viewing = self.pictures.viewing.as_ref()?;
        let (at, count) = (viewing.at, viewing.pictures.len());
        let picture = viewing.pictures[at].clone();
        let whole = window.viewport_size();
        // As large as it is on the screen's own pixels, if there's room.
        let scale = window.scale_factor();
        let space = |s: f32| (s * scale).max(1.) as u32;
        let (width, height) = fit(
            picture.width,
            picture.height,
            space(f32::from(whole.width) - 2. * VIEW_SIDE),
            space(f32::from(whole.height) - VIEW_TOP - VIEW_BOTTOM),
        );
        let (width, height) = (width as f32 / scale, height as f32 / scale);
        let large = Spot::of(&picture, true);
        let inside = self.render_picture(large.clone(), width, height, 6., window, cx);
        let failed = inside.as_ref().err().copied();
        let ready = picture.moves
            || self
                .pictures
                .stills
                .get(&large)
                .is_some_and(|s| s.image.is_some());
        // Until it's there, the one from the chat has to do.
        let small = Spot::of(&picture, false);
        let meanwhile = self.pictures.stills.get_mut(&small).filter(|_| !ready);
        let meanwhile = meanwhile.and_then(|still| {
            still.used = Instant::now();
            still.image.clone()
        });
        let content = match (failed, meanwhile) {
            (Some(why), _) => div()
                .p(px(20.))
                .text_color(palette::soft())
                .child(why)
                .into_any_element(),
            (None, Some(image)) => div()
                .size_full()
                .relative()
                .child(drawing(image, 6.))
                .child(div().absolute().size_full().children(inside))
                .into_any_element(),
            (None, None) => div().size_full().children(inside).into_any_element(),
        };
        let shown = div()
            .id("large-picture")
            .debug_selector(|| "large-picture".into())
            .occlude()
            .flex_none()
            .when(failed.is_none(), |d| d.w(px(width)).h(px(height)))
            .child(content);

        let arrow = |name, picture, tip, by: isize, there: bool, cx: &mut Context<Self>| {
            div()
                .w(px(VIEW_SIDE))
                .flex_none()
                .flex()
                .justify_center()
                .when(there, |d| {
                    d.child(round_button(name, picture, tip, Look::Dark, 46.).on_click(
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.view_next(by, cx);
                        }),
                    ))
                })
        };
        let about = format!(
            "{}  ·  {}×{}  ·  {}",
            picture.name,
            picture.width,
            picture.height,
            megabytes(picture.size)
        );
        let (to_save, to_copy) = (picture.clone(), picture.clone());
        let controls = strip()
            .debug_selector(|| "picture-controls".into())
            .occlude()
            .max_w(relative(0.94))
            .child(div().min_w_0().truncate().child(about))
            .when(count > 1, |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_color(palette::soft())
                        .child(format!("{} of {count}", at + 1)),
                )
            })
            .child(
                round_button("copy-picture", "copy", "Copy", Look::Plain, 38.)
                    .on_click(cx.listener(move |this, _, _, cx| this.copy_picture(&to_copy, cx))),
            )
            .child(
                round_button("save-picture", "save", "Save", Look::Plain, 38.)
                    .on_click(cx.listener(move |this, _, _, cx| this.save_picture(&to_save, cx))),
            )
            .child(
                accent(text_button("close-picture", "Close")).on_click(cx.listener(
                    |this, _, window, cx| {
                        this.close_picture(window, cx);
                    },
                )),
            );
        Some(
            div()
                .id("viewer")
                .debug_selector(|| "viewer".into())
                .absolute()
                .inset_0()
                .occlude()
                .bg(palette::night().opacity(0.94))
                .flex()
                .flex_col()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.close_picture(window, cx);
                }))
                .child(
                    div()
                        .flex_none()
                        .h(px(VIEW_TOP))
                        .pr(px(10.))
                        .flex()
                        .items_center()
                        .child(frame::moves_window("over-picture").flex_1().h_full())
                        .children(frame::buttons(window)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .items_center()
                        .child(arrow(
                            "previous-picture",
                            "previous",
                            "Previous",
                            -1,
                            at > 0,
                            cx,
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(shown),
                        )
                        .child(arrow("next-picture", "next", "Next", 1, at + 1 < count, cx)),
                )
                .child(
                    div()
                        .flex_none()
                        .h(px(VIEW_BOTTOM))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(controls),
                )
                .into_any_element(),
        )
    }

    /// The file as it was sent.
    fn whole_file(
        &self,
        picture: &Picture,
        cx: &mut Context<Self>,
    ) -> impl Future<Output = Result<Arc<[u8]>, String>> + use<> {
        let key = (picture.id.clone(), Copy::Whole);
        let here = match self.pictures.packed.get(&key) {
            Some(Packed::Here { content, .. }) => Some(content.clone()),
            _ => None,
        };
        let api = self.api.clone();
        let fetched = on_tokio(cx, async move {
            match here {
                Some(content) => Ok(content),
                None => api.picture(&key.0, key.1).await.map(Into::into),
            }
        });
        async move { fetched.await.map_err(|err| err.to_string()) }
    }

    fn save_picture(&mut self, picture: &Picture, cx: &mut Context<Self>) {
        let folder = dirs::download_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_default();
        let place = cx.prompt_for_new_path(&folder, Some(&picture.name));
        let content = self.whole_file(picture, cx);
        cx.spawn(async move |this, cx| {
            let place = match place.await {
                Ok(Ok(Some(place))) => place,
                Ok(Err(err)) => {
                    let text = format!("Can't show your folders: {err:#}");
                    let _ = this.update(cx, |this, cx| this.notify_error(text, cx));
                    return;
                }
                _ => return,
            };
            let saved = match content.await {
                Ok(content) => {
                    let written = cx
                        .background_executor()
                        .spawn(async move { std::fs::write(place, content) });
                    written.await.map_err(|err| err.to_string())
                }
                Err(err) => Err(err),
            };
            let _ = this.update(cx, |this, cx| match saved {
                Ok(()) => this.notify(Notification::success("The picture is saved"), cx),
                Err(err) => this.notify_error(format!("Couldn't save the picture: {err}"), cx),
            });
        })
        .detach();
    }

    /// The large one.
    pub(super) fn copy_viewed(&mut self, cx: &mut Context<Self>) {
        if let Some(viewing) = &self.pictures.viewing {
            let picture = viewing.pictures[viewing.at].clone();
            self.copy_picture(&picture, cx);
        }
    }

    fn copy_picture(&mut self, picture: &Picture, cx: &mut Context<Self>) {
        let content = self.whole_file(picture, cx);
        cx.spawn(async move |this, cx| {
            let copied = match content.await {
                Ok(content) => {
                    let made = cx.background_executor().spawn(async move {
                        pictures::for_clipboard(&pictures::decode(&content)?)
                    });
                    made.await.map_err(|err| format!("{err:#}"))
                }
                Err(err) => Err(err),
            };
            let _ = this.update(cx, |this, cx| {
                let copied = copied.and_then(|(png, bitmap)| {
                    copy_for_others(png, &bitmap, cx).map_err(|err| format!("{err:#}"))
                });
                match copied {
                    Ok(()) => this.notify(Notification::success("The picture is copied"), cx),
                    Err(err) => this.notify_error(format!("Couldn't copy the picture: {err}"), cx),
                }
            });
        })
        .detach();
    }
}

fn copy_for_others(png: Vec<u8>, bitmap: &[u8], cx: &mut App) -> anyhow::Result<()> {
    #[cfg(all(windows, not(test)))]
    {
        let _ = cx;
        nerve_app::clipboard::write(&png, bitmap)
    }
    #[cfg(any(not(windows), test))]
    {
        let _ = bitmap;
        let image = gpui::Image::from_bytes(gpui::ImageFormat::Png, png);
        cx.write_to_clipboard(gpui::ClipboardItem::new_image(&image));
        Ok(())
    }
}
