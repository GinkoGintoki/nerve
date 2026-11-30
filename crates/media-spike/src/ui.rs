//! The window: received video, scaled to fit, with a live stats overlay.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use gpui::{
    App, Application, Bounds, Context, ImageSource, ObjectFit, RenderImage, SharedString, Window,
    WindowBounds, WindowOptions, div, img, prelude::*, px, rgb, size,
};

use crate::media::Outputs;
use crate::stats::{PAINTED, Sample};
use crate::{Args, Source};

struct VideoView {
    title: SharedString,
    /// Newest decoded frame. Frames replaced before they were ever painted are
    /// simply dropped; only painted ones live in the GPU atlas.
    frame: Option<Arc<RenderImage>>,
    /// The image used by the previous paint, removed from the atlas once replaced.
    last_painted: Option<Arc<RenderImage>>,
    stats: Option<Sample>,
    painted_new_frame: bool,
}

impl Render for VideoView {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(previous) = self.last_painted.take()
            && self
                .frame
                .as_ref()
                .is_none_or(|f| !Arc::ptr_eq(f, &previous))
        {
            let _ = window.drop_image(previous);
        }
        self.last_painted = self.frame.clone();
        if std::mem::take(&mut self.painted_new_frame) {
            PAINTED.fetch_add(1, Ordering::Relaxed);
        }

        let video = match &self.frame {
            Some(frame) => div().size_full().child(
                img(ImageSource::Render(frame.clone()))
                    .size_full()
                    .object_fit(ObjectFit::Contain),
            ),
            None => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(rgb(0x8b8f98))
                .child("waiting for first frame…"),
        };

        let lines = self
            .stats
            .as_ref()
            .map(Sample::overlay)
            .unwrap_or_else(|| vec!["measuring…".into()]);

        div()
            .size_full()
            .relative()
            .bg(rgb(0x0e0f12))
            .child(video)
            .child(
                div()
                    .absolute()
                    .top_3()
                    .left_3()
                    .p_3()
                    .rounded_lg()
                    .bg(gpui::rgba(0x0e0f12d0))
                    .border_1()
                    .border_color(rgb(0x2a2d35))
                    .text_xs()
                    .text_color(rgb(0xe6e7ea))
                    .font_family("Menlo")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(0x9aa4ff))
                            .child(self.title.clone()),
                    )
                    .children(lines.into_iter().map(|line| div().child(line))),
            )
    }
}

pub fn run(outputs: Outputs, args: Args) {
    Application::new().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1280.), px(760.)), cx);
        let source = match args.source {
            Source::Screen => "screen",
            Source::Pattern => "test pattern",
        };
        let title: SharedString = format!(
            "Nerve media test · {source} · {} · target {} fps / {:.0} Mbps",
            args.codec.mime(),
            args.fps,
            args.bitrate_mbps
        )
        .into();

        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(title.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_, cx| {
                cx.new(|cx| {
                    let Outputs {
                        mut frames,
                        mut stats,
                    } = outputs;
                    cx.spawn(async move |this, cx| {
                        while frames.changed().await.is_ok() {
                            let frame = frames.borrow_and_update().clone();
                            let alive = this.update(cx, |view: &mut VideoView, cx| {
                                view.frame = frame;
                                view.painted_new_frame = true;
                                cx.notify();
                            });
                            if alive.is_err() {
                                break;
                            }
                        }
                    })
                    .detach();
                    cx.spawn(async move |this, cx| {
                        while stats.changed().await.is_ok() {
                            let sample = stats.borrow_and_update().clone();
                            if this
                                .update(cx, |view: &mut VideoView, cx| {
                                    view.stats = sample;
                                    cx.notify();
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    })
                    .detach();
                    VideoView {
                        title,
                        frame: None,
                        last_painted: None,
                        stats: None,
                        painted_new_frame: false,
                    }
                })
            },
        )
        .expect("open window");
        cx.on_window_closed(|cx| cx.quit()).detach();
        cx.activate(true);
    });
}
