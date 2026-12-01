//! The window: a sign-in screen, then the chat screen.

mod chat;
mod login;

use std::future::Future;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext, Application, Bounds, Context, Entity, Global, Hsla, IntoElement, KeyBinding,
    ParentElement, Render, SharedString, Styled, Window, WindowBounds, WindowOptions, div, hsla,
    px, size,
};
use gpui_component::{Root, Theme, ThemeMode};
use nerve_app::client::Api;
use nerve_app::config::{self, SavedSession};
use nerve_proto::User;

use chat::{ChatEvent, ChatView};
use login::{LoginEvent, LoginView};

/// Process-wide things the views need.
struct Globals {
    runtime: tokio::runtime::Handle,
    config_dir: PathBuf,
}

impl Global for Globals {}

/// Run a networking future on Tokio and get its result back on the UI side.
fn on_tokio<T, F>(cx: &App, future: F) -> impl Future<Output = T> + use<T, F>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let task = cx.global::<Globals>().runtime.spawn(future);
    async move { task.await.expect("network task panicked") }
}

/// A signed-in session handed from the sign-in screen to the chat screen.
#[derive(Clone)]
pub struct Session {
    pub api: Api,
    pub user: User,
}

fn save_session(cx: &App, session: &SavedSession) {
    let dir = &cx.global::<Globals>().config_dir;
    if let Err(err) = config::save(dir, session) {
        eprintln!("couldn't save the sign-in: {err}");
    }
}

fn saved_session(cx: &App) -> Option<SavedSession> {
    config::load(&cx.global::<Globals>().config_dir)
}

/// Colors used outside gpui-component's widgets.
mod palette {
    use gpui::{Hsla, rgb};

    pub fn bg() -> Hsla {
        rgb(0x1b1c21).into()
    }
    pub fn sidebar() -> Hsla {
        rgb(0x15161a).into()
    }
    pub fn panel() -> Hsla {
        rgb(0x202127).into()
    }
    pub fn hover() -> Hsla {
        rgb(0x2a2c34).into()
    }
    pub fn selected() -> Hsla {
        rgb(0x33364a).into()
    }
    pub fn border() -> Hsla {
        rgb(0x2a2c33).into()
    }
    pub fn text() -> Hsla {
        rgb(0xe8e9ed).into()
    }
    pub fn muted() -> Hsla {
        rgb(0x8d909b).into()
    }
    pub fn faint() -> Hsla {
        rgb(0x5f626c).into()
    }
    pub fn accent() -> Hsla {
        rgb(0x7c8cff).into()
    }
    pub fn online() -> Hsla {
        rgb(0x3fbf7f).into()
    }
    pub fn danger() -> Hsla {
        rgb(0xf06a6a).into()
    }
    pub fn owner() -> Hsla {
        rgb(0xf2c46d).into()
    }
}

/// A stable, pleasant color per user for avatars.
fn user_color(id: i64) -> Hsla {
    let hue = ((id as u64).wrapping_mul(0x9E37_79B9) % 360) as f32 / 360.0;
    hsla(hue, 0.55, 0.55, 1.0)
}

/// Round avatar with the person's initial.
fn avatar(user_id: i64, name: &str, diameter: f32) -> impl IntoElement {
    let initial: SharedString = name
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect::<String>())
        .unwrap_or_else(|| "?".into())
        .into();
    div()
        .flex_none()
        .size(px(diameter))
        .rounded_full()
        .bg(user_color(user_id))
        .flex()
        .items_center()
        .justify_center()
        .text_color(gpui::white())
        .text_size(px(diameter * 0.45))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(initial)
}

enum Screen {
    Login(Entity<LoginView>),
    Chat(Entity<ChatView>),
}

struct NerveApp {
    screen: Screen,
}

impl NerveApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut app = Self {
            screen: Screen::Login(cx.new(|cx| LoginView::new(None, window, cx))),
        };
        let saved = saved_session(cx);
        let resume = saved.as_ref().and_then(|s| {
            let token = s.token.clone()?;
            Some(Api::new(&s.server).ok()?.with_token(token))
        });
        match resume {
            // Signed in before: go straight to chat; it returns to the
            // sign-in screen if the session was revoked.
            Some(api) => app.show_chat(api, None, window, cx),
            None => app.show_login(None, window, cx),
        }
        app
    }

    fn show_login(
        &mut self,
        notice: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved = saved_session(cx);
        let view = cx.new(|cx| {
            let mut login = LoginView::new(saved, window, cx);
            if let Some(notice) = notice {
                login.set_notice(notice);
            }
            login
        });
        cx.subscribe_in(&view, window, |this, _, event, window, cx| match event {
            LoginEvent::SignedIn(session) => {
                let session = session.clone();
                this.show_chat(session.api, Some(session.user), window, cx);
            }
        })
        .detach();
        self.screen = Screen::Login(view);
        cx.notify();
    }

    fn show_chat(
        &mut self,
        api: Api,
        user: Option<User>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.new(|cx| ChatView::new(api, user, window, cx));
        cx.subscribe_in(&view, window, |this, _, event, window, cx| match event {
            ChatEvent::SignedOut { notice } => this.show_login(notice.clone(), window, cx),
        })
        .detach();
        self.screen = Screen::Chat(view);
        cx.notify();
    }
}

/// How many times the window has been laid out; the smoke test checks it.
static FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Render for NerveApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        FRAMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let screen = match &self.screen {
            Screen::Login(view) => view.clone().into_any_element(),
            Screen::Chat(view) => view.clone().into_any_element(),
        };
        div()
            .size_full()
            .bg(palette::bg())
            .text_color(palette::text())
            .font_family(cx.global::<Theme>().font_family.clone())
            .child(screen)
            .children(Root::render_notification_layer(window, cx))
    }
}

pub fn run(runtime: tokio::runtime::Handle, config_dir: PathBuf, smoke: Option<Duration>) {
    Application::new().run(move |cx: &mut App| {
        if let Some(stay) = smoke {
            run_smoke_test(stay, cx);
        }
        gpui_component::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);
        {
            let theme = Theme::global_mut(cx);
            theme.primary = palette::accent();
            theme.primary_hover = palette::accent().opacity(0.85);
            theme.primary_active = palette::accent().opacity(0.7);
            theme.primary_foreground = gpui::white();
            theme.background = palette::bg();
            theme.radius = px(6.);
        }
        cx.set_global(Globals {
            runtime,
            config_dir,
        });
        cx.bind_keys([
            KeyBinding::new("enter", chat::Send, Some("Composer > Input")),
            KeyBinding::new(
                "shift-enter",
                gpui_component::input::Enter { secondary: false },
                Some("Composer > Input"),
            ),
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("ctrl-q", Quit, None),
        ]);
        cx.on_action(|_: &Quit, cx| cx.quit());

        let screen = cx.primary_display().map(|d| d.bounds().size);
        let bounds = Bounds::centered(None, window_size(screen), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(MIN_WIDTH), px(MIN_HEIGHT))),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("Nerve".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| {
                let app = cx.new(|cx| NerveApp::new(window, cx));
                cx.new(|cx| Root::new(app, window, cx))
            },
        )
        .expect("open window");
        cx.on_window_closed(|cx| cx.quit()).detach();
        cx.activate(true);
    });
}

gpui::actions!(nerve, [Quit]);

/// 1180×760, shrunk on small screens (a 1366×768 laptop, a 1024×768 VM) so
/// the whole window fits with room for the menu bar, Dock or taskbar.
fn window_size(screen: Option<gpui::Size<gpui::Pixels>>) -> gpui::Size<gpui::Pixels> {
    let (mut width, mut height) = (1180f32, 760f32);
    if let Some(screen) = screen {
        width = width.min(f32::from(screen.width) * 0.9);
        height = height.min(f32::from(screen.height) * 0.8);
    }
    size(px(width.max(MIN_WIDTH)), px(height.max(MIN_HEIGHT)))
}

const MIN_WIDTH: f32 = 760.;
const MIN_HEIGHT: f32 = 480.;

/// Pass once the window has opened and kept redrawing for `stay` (long
/// enough for CI to take a screenshot). Fail if nothing is drawn within 30 s,
/// or if the window drew once and then stopped (its frame loop never started).
fn run_smoke_test(stay: Duration, cx: &mut App) {
    use std::io::Write;
    use std::sync::atomic::Ordering;
    let started = Instant::now();
    cx.spawn(async move |cx| {
        let mut first_frame: Option<Instant> = None;
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            // Ask for a redraw every tick, so a live window keeps counting frames.
            let _ = cx.refresh();
            let frames = FRAMES.load(Ordering::Relaxed);
            if frames > 0 && first_frame.is_none() {
                first_frame = Some(Instant::now());
                println!(
                    "smoke test: window drawn {} ms after start",
                    started.elapsed().as_millis()
                );
            }
            if first_frame.is_some_and(|t| t.elapsed() >= stay) {
                if frames < 5 {
                    eprintln!(
                        "smoke test FAILED: window drew {frames} frame(s), then stopped redrawing"
                    );
                    std::process::exit(1);
                }
                println!("smoke test passed: {frames} frames laid out");
                let _ = std::io::stdout().flush();
                std::process::exit(0);
            }
            if started.elapsed() > Duration::from_secs(30) {
                eprintln!("smoke test FAILED: no frame drawn within 30 s");
                std::process::exit(1);
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fit(w: f32, h: f32) -> (f32, f32) {
        let s = window_size(Some(size(px(w), px(h))));
        (f32::from(s.width), f32::from(s.height))
    }

    #[test]
    fn window_fits_the_screen() {
        assert_eq!(
            fit(1920., 1080.),
            (1180., 760.),
            "full size on a normal screen"
        );
        assert_eq!(fit(1440., 900.), (1180., 720.), "MacBook Air: shorter");
        let (w, h) = fit(1366., 768.);
        assert!(w <= 1180. && h + 70. <= 768., "1366×768 laptop: {w}×{h}");
        let (w, h) = fit(1024., 768.);
        assert!(w + 40. <= 1024. && h + 70. <= 768., "1024×768: {w}×{h}");
        assert_eq!(fit(800., 500.), (760., 480.), "never below the minimum");
        assert_eq!(
            window_size(None),
            size(px(1180.), px(760.)),
            "no display info"
        );
    }
}
