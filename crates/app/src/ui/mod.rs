//! The window: a sign-in screen, then the chat screen.

mod art;
mod chat;
mod frame;
mod login;
mod setup;
mod widgets;

use std::future::Future;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext, Application, Bounds, Context, Entity, FontWeight, Global, IntoElement,
    KeyBinding, ParentElement, Render, SharedString, Styled, Window, WindowBounds, WindowOptions,
    div, px, relative, size,
};
use gpui_component::{Root, Theme, ThemeMode};
use nerve_app::client::Api;
use nerve_app::config::{self, SavedSession};
use nerve_app::updater::Updater;
use nerve_proto::User;

use chat::{ChatEvent, ChatView};
use login::{LoginEvent, LoginView};
pub use setup::{Ask, Setup};
use setup::{SetupEvent, SetupView};

/// Process-wide things the views need.
struct Globals {
    runtime: tokio::runtime::Handle,
    config_dir: PathBuf,
    /// Only in releases.
    updater: Option<Updater>,
    /// Only if this one isn't installed, but could be.
    setup: Option<Setup>,
}

impl Global for Globals {}

impl Globals {
    #[cfg(test)]
    fn for_tests(config_dir: &std::path::Path) -> Self {
        // One for all tests and never stopped: Windows takes seconds to find
        // out that nothing listens somewhere, longer than a test runs.
        static RUNTIME: std::sync::LazyLock<tokio::runtime::Runtime> =
            std::sync::LazyLock::new(|| tokio::runtime::Runtime::new().unwrap());
        Self {
            runtime: RUNTIME.handle().clone(),
            config_dir: config_dir.to_owned(),
            updater: None,
            setup: None,
        }
    }
}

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

/// The app's colors.
mod palette {
    use gpui::{Hsla, rgb, rgba};

    /// Behind messages.
    pub fn bg() -> Hsla {
        rgb(0x151a28).into()
    }
    pub fn sidebar() -> Hsla {
        rgb(0x10141f).into()
    }
    /// Voice channels, panels.
    pub fn card() -> Hsla {
        rgb(0x1b2134).into()
    }
    /// The message box, the selected channel, what you point at.
    pub fn field() -> Hsla {
        rgb(0x232a3d).into()
    }
    /// The chosen one of several, and the back of a switch that's off.
    pub fn chosen() -> Hsla {
        rgb(0x39425c).into()
    }
    pub fn border() -> Hsla {
        rgb(0x2f3852).into()
    }
    pub fn text() -> Hsla {
        rgb(0xe6e9f2).into()
    }
    /// Channels that aren't selected, icons.
    pub fn soft() -> Hsla {
        rgb(0xaab2c5).into()
    }
    pub fn muted() -> Hsla {
        rgb(0x9aa3b8).into()
    }
    /// The one color that stands for "on", "talking" and "do this".
    pub fn accent() -> Hsla {
        rgb(0x8ce5d0).into()
    }
    pub fn accent_over() -> Hsla {
        rgb(0xaeeede).into()
    }
    pub fn on_accent() -> Hsla {
        rgb(0x10142a).into()
    }
    /// Text about something that went wrong.
    pub fn danger() -> Hsla {
        rgb(0xffb3a8).into()
    }
    /// Behind such text.
    pub fn alarm() -> Hsla {
        rgb(0x4a2430).into()
    }
    pub fn leave() -> Hsla {
        rgb(0xd23f52).into()
    }
    pub fn leave_over() -> Hsla {
        rgb(0xe2586a).into()
    }
    pub fn live() -> Hsla {
        rgb(0xffd3cb).into()
    }
    pub fn live_text() -> Hsla {
        rgb(0x7a1f22).into()
    }
    pub fn owner() -> Hsla {
        rgb(0xffd98c).into()
    }
    /// The darkest part of the landscape.
    pub fn night() -> Hsla {
        rgb(0x12152a).into()
    }
    /// Buttons over the landscape.
    pub fn disc() -> Hsla {
        rgba(0x0f1220bd).into()
    }
    /// Whole columns over the landscape.
    pub fn glass() -> Hsla {
        rgba(0x101421ed).into()
    }
}

/// gpui-component's widgets in the app's colors.
fn set_theme(cx: &mut App) {
    Theme::change(ThemeMode::Dark, None, cx);
    let theme = Theme::global_mut(cx);
    theme.font_family = art::FONT.into();
    theme.font_size = px(15.);
    theme.radius = px(13.);
    theme.radius_lg = px(18.);
    theme.background = palette::bg();
    theme.foreground = palette::text();
    theme.muted_foreground = palette::muted();
    theme.border = palette::border();
    theme.input = palette::chosen();
    theme.ring = palette::accent();
    theme.caret = palette::accent();
    theme.selection = palette::accent().opacity(0.3);
    theme.popover = palette::card();
    theme.popover_foreground = palette::text();
    theme.primary = palette::accent();
    theme.primary_hover = palette::accent_over();
    theme.primary_active = palette::accent();
    theme.primary_foreground = palette::on_accent();
    theme.success = palette::accent();
    theme.danger = palette::danger();
    theme.switch = palette::chosen();
    theme.switch_thumb = gpui::white();
    theme.slider_bar = palette::accent();
    theme.slider_thumb = gpui::white();
    theme.scrollbar_thumb = palette::chosen();
}

enum Screen {
    Login(Entity<LoginView>),
    Chat(Entity<ChatView>),
    /// With what was there before, which goes on after a no.
    Setup(Entity<SetupView>, Option<Box<Screen>>),
}

/// Left of what is on the landscape. On a Mac, the window's buttons are there:
/// in a low window the sign-in form reaches up to them.
const LEFT: f32 = if frame::LEFT_OF_TOP_ROW > 0. {
    frame::LEFT_OF_TOP_ROW + 14.
} else {
    28.
};

/// A whole window with the landscape, and one thing on it.
fn on_the_landscape(window: &Window, thing: impl IntoElement) -> impl IntoElement {
    div()
        .relative()
        .size_full()
        .bg(palette::night())
        .child(art::landscape(art::Landscape::Tall))
        .child(
            frame::moves_window("title-bar")
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .h(px(60.)),
        )
        .child(
            div()
                .absolute()
                .top(px(8.))
                .right(px(10.))
                .children(frame::buttons(window)),
        )
        // For whoever has to say which one they have.
        .child(
            div()
                .absolute()
                .bottom(px(12.))
                .right(px(18.))
                .text_size(px(13.))
                .text_color(palette::soft())
                .child(this_version()),
        )
        .child(
            div()
                .size_full()
                .pl(px(LEFT))
                .pr(px(28.))
                .py(px(10.))
                .flex()
                .items_center()
                .child(thing),
        )
}

/// What this program is called.
fn this_version() -> SharedString {
    match nerve_update::RELEASE {
        Some(version) => format!("Nerve {version}").into(),
        None => "Nerve, a test build".into(),
    }
}

struct NerveApp {
    screen: Screen,
}

impl NerveApp {
    fn new(ask: Option<(Setup, Ask)>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut app = Self {
            screen: Screen::Login(cx.new(|cx| LoginView::new(None, window, cx))),
        };
        match ask {
            Some((setup, ask)) => app.ask(setup, ask, None, window, cx),
            None => app.sign_in(window, cx),
        }
        app
    }

    /// `before`: what goes on after a no, or nothing has started yet.
    fn ask(
        &mut self,
        setup: Setup,
        ask: Ask,
        before: Option<Box<Screen>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.new(|_| SetupView::new(setup, ask));
        cx.subscribe_in(&view, window, |this, _, event, window, cx| match event {
            SetupEvent::No => {
                let before = match &mut this.screen {
                    Screen::Setup(_, before) => before.take(),
                    _ => None,
                };
                match before {
                    Some(before) => this.screen = *before,
                    None => this.sign_in(window, cx),
                }
                cx.notify();
            }
        })
        .detach();
        self.screen = Screen::Setup(view, before);
        cx.notify();
    }

    fn sign_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let saved = saved_session(cx);
        let resume = saved.as_ref().and_then(|s| {
            let token = s.token.clone()?;
            let api = Api::known(&s.server, s.identity.clone()).ok()?;
            Some(api.with_token(token))
        });
        match resume {
            // Signed in before: go straight to chat; it returns to the
            // sign-in screen if the session was revoked.
            Some(api) => self.show_chat(api, None, window, cx),
            None => self.show_login(None, window, cx),
        }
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
            ChatEvent::Install => {
                let Some(setup) = cx.global::<Globals>().setup.clone() else {
                    return;
                };
                let Screen::Chat(chat) = &this.screen else {
                    return;
                };
                let before = Box::new(Screen::Chat(chat.clone()));
                let ask = Ask::Install { instead_of: None };
                this.ask(setup, ask, Some(before), window, cx);
            }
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
            Screen::Setup(view, _) => view.clone().into_any_element(),
        };
        div()
            .size_full()
            .bg(palette::bg())
            .text_color(palette::text())
            .font_family(cx.global::<Theme>().font_family.clone())
            .font_weight(FontWeight::MEDIUM)
            .text_size(px(15.))
            .line_height(relative(1.45))
            .child(screen)
            // Below the window's buttons.
            .child(
                div()
                    .absolute()
                    .top(px(52.))
                    .right(px(8.))
                    .children(Root::render_notification_layer(window, cx)),
            )
    }
}

fn bind_keys(cx: &mut App) {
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
}

/// `ask`: a question that comes before everything else.
pub fn run(
    runtime: tokio::runtime::Handle,
    config_dir: PathBuf,
    updater: Option<Updater>,
    setup: Option<Setup>,
    ask: Option<Ask>,
    smoke: Option<Duration>,
) {
    let app = Application::new().with_assets(art::Assets);
    app.run(move |cx: &mut App| {
        if let Some(stay) = smoke {
            run_smoke_test(stay, cx);
        }
        gpui_component::init(cx);
        art::load_fonts(cx);
        set_theme(cx);
        if let Some(updater) = updater.clone() {
            runtime.spawn(updater.tidy_later());
        }
        cx.set_global(Globals {
            runtime,
            config_dir,
            updater,
            setup: setup.clone().filter(|s| !s.home.program().is(&s.program)),
        });
        bind_keys(cx);
        cx.on_action(|_: &Quit, cx| cx.quit());

        let screen = cx.primary_display().map(|d| d.bounds().size);
        let wanted = match ask {
            // Nothing else comes after it.
            Some(Ask::Remove) => size(px(MIN_WIDTH), px(MIN_HEIGHT)),
            _ => window_size(screen),
        };
        let bounds = Bounds::centered(None, wanted, cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(MIN_WIDTH), px(MIN_HEIGHT))),
                titlebar: Some(frame::options()),
                ..Default::default()
            },
            |window, cx| {
                let app = cx.new(|cx| NerveApp::new(setup.zip(ask), window, cx));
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
