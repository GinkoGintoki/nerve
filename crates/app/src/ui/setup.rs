//! Asks whether to install Nerve on this computer (Windows only), at the first
//! start of a downloaded one, and whether to remove it again.

use gpui::prelude::FluentBuilder;
use gpui::{
    Context, Div, EventEmitter, FontWeight, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div, px,
};
use nerve_app::config;
use nerve_setup::Home;
use nerve_update::{Program, Version};

use super::widgets::{accent, switch_row, text_button};
use super::{Globals, on_the_landscape, on_tokio, palette};

/// A Nerve that isn't installed, but could be.
#[derive(Clone)]
pub struct Setup {
    pub home: Home,
    /// The one that is running.
    pub program: Program,
    pub version: Version,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// `instead_of`: the version that is installed.
    Install {
        instead_of: Option<Version>,
    },
    Remove,
}

pub enum SetupEvent {
    /// Go on without. There's nothing more to do after a yes: then another
    /// program goes on, or none.
    No,
}

pub struct SetupView {
    setup: Setup,
    ask: Ask,
    /// When removing it: the sign-in and settings, too.
    forget: bool,
    busy: bool,
    pub(super) error: Option<SharedString>,
}

impl EventEmitter<SetupEvent> for SetupView {}

impl SetupView {
    pub fn new(setup: Setup, ask: Ask) -> Self {
        Self {
            setup,
            ask,
            forget: false,
            busy: false,
            error: None,
        }
    }

    fn yes(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let (setup, ask, forget) = (self.setup.clone(), self.ask.clone(), self.forget);
        let config_dir = cx.global::<Globals>().config_dir.clone();
        let work = move || match ask {
            Ask::Install { .. } => {
                setup.home.install(&setup.program, &setup.version)?;
                log::info!("Nerve {} is installed", setup.version);
                // It waits until this one has ended.
                Ok(nerve_update::start_again(&setup.home.program())?)
            }
            Ask::Remove => {
                setup.home.remove()?;
                if forget {
                    config::forget(&config_dir);
                }
                Ok(())
            }
        };
        let done = on_tokio(cx, async move {
            tokio::task::spawn_blocking(work)
                .await
                .unwrap_or_else(|err| Err(err.into()))
        });
        cx.spawn(async move |this, cx| {
            let done: anyhow::Result<()> = done.await;
            let _ = this.update(cx, |this, cx| match done {
                Ok(()) => cx.quit(),
                Err(err) => {
                    log::warn!("{:?} didn't work: {err:#}", this.ask);
                    this.busy = false;
                    this.error = Some(format!("That didn't work. {err:#}").into());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn no(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if self.ask == Ask::Remove {
            cx.quit();
            return;
        }
        config::decline_install(&cx.global::<Globals>().config_dir);
        cx.emit(SetupEvent::No);
    }
}

struct Words {
    title: SharedString,
    text: Vec<SharedString>,
    yes: &'static str,
    no: &'static str,
}

impl Ask {
    fn words(&self, version: &Version) -> Words {
        match self {
            Ask::Install { instead_of: None } => Words {
                title: "Install Nerve?".into(),
                text: vec![
                    "It gets its own place on this computer, and shortcuts on the desktop and in \
                     the Start menu. It keeps itself up to date there."
                        .into(),
                    "Afterwards, you can delete the file that you downloaded.".into(),
                ],
                yes: "Install",
                no: "Just open it",
            },
            Ask::Install {
                instead_of: Some(old),
            } => Words {
                title: "Update Nerve?".into(),
                text: vec![
                    format!("Nerve {old} is installed on this computer. This is {version}.").into(),
                    "Your sign-in and settings stay as they are.".into(),
                ],
                yes: "Update",
                no: "Just open it",
            },
            Ask::Remove => Words {
                title: "Remove Nerve?".into(),
                text: vec!["Your account and messages stay on the server.".into()],
                yes: "Remove",
                no: "Keep it",
            },
        }
    }
}

impl Render for SetupView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let words = self.ask.words(&self.setup.version);
        let busy = self.busy;
        let button = |button: Stateful<Div>| button.h(px(48.)).text_size(px(16.));
        let yes = if busy { "One moment…" } else { words.yes };
        let card = div()
            .debug_selector(|| "setup".into())
            .occlude()
            .w(px(400.))
            .px(px(30.))
            .py(px(26.))
            .rounded(px(28.))
            .bg(palette::glass())
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(
                div()
                    .text_size(px(30.))
                    .line_height(px(38.))
                    .font_weight(FontWeight::EXTRA_BOLD)
                    .text_color(gpui::white())
                    .child(words.title),
            )
            .children(
                words
                    .text
                    .into_iter()
                    .map(|text| div().text_color(palette::soft()).child(text)),
            )
            .when(self.ask == Ask::Remove, |d| {
                let label = "Also forget my sign-in and settings";
                d.child(
                    switch_row("forget", label, None, self.forget).when(!busy, |d| {
                        d.on_click(cx.listener(|this, _, _, cx| {
                            this.forget = !this.forget;
                            cx.notify();
                        }))
                    }),
                )
            })
            .when_some(self.error.clone(), |d, error| {
                d.child(
                    div()
                        .debug_selector(|| "error".into())
                        .text_color(palette::danger())
                        .child(error),
                )
            })
            .child(
                button(accent(text_button("yes", yes)))
                    .mt(px(4.))
                    .when(busy, |d| d.opacity(0.6).cursor_default())
                    .on_click(cx.listener(|this, _, _, cx| this.yes(cx))),
            )
            .child(
                button(text_button("no", words.no))
                    .when(busy, |d| d.opacity(0.6).cursor_default())
                    .on_click(cx.listener(|this, _, _, cx| this.no(cx))),
            );
        on_the_landscape(window, card.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use gpui::{AppContext, Bounds, Entity, Modifiers, TestAppContext, VisualTestContext, size};
    use gpui_component::Root;

    use super::*;

    struct Opened {
        view: Entity<SetupView>,
        config: tempfile::TempDir,
        /// How often the answer was no.
        declined: Arc<Mutex<usize>>,
    }

    fn open(ask: Ask, cx: &mut TestAppContext) -> (Opened, &mut VisualTestContext) {
        let config = tempfile::tempdir().unwrap();
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(Globals::for_tests(config.path()));
        });
        let computer = config.path().join("computer");
        let setup = Setup {
            home: Home::at(
                computer.join("Nerve"),
                Vec::new(),
                format!(r"Software\Nerve-test-{}-window", std::process::id()),
            ),
            // Not there: installing it fails.
            program: Program::at(computer.join("nerve-windows-x64.exe")),
            version: Version::new(0, 10, 12),
        };
        let mut view = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let asks = AppContext::new(cx, |_| SetupView::new(setup, ask));
            view = Some(asks.clone());
            Root::new(asks, window, cx)
        });
        let (view, declined) = (view.unwrap(), Arc::<Mutex<usize>>::default());
        let count = declined.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, _: &SetupEvent, _| {
                *count.lock().unwrap() += 1
            })
            .detach();
        });
        let opened = Opened {
            view,
            config,
            declined,
        };
        (opened, cx)
    }

    fn click(cx: &mut VisualTestContext, what: &'static str) {
        let place = cx.debug_bounds(what).expect(what).center();
        cx.simulate_click(place, Modifiers::default());
        cx.run_until_parked();
    }

    fn every_question() -> [Ask; 3] {
        let instead_of = Some(Version::new(0, 10, 11));
        [
            Ask::Install { instead_of: None },
            Ask::Install { instead_of },
            Ask::Remove,
        ]
    }

    #[gpui::test]
    fn every_question_fits_into_every_window(cx: &mut TestAppContext) {
        for ask in every_question() {
            let (opened, cx) = open(ask.clone(), cx);
            opened.view.update(cx, |view, cx| {
                view.error = Some("That didn't work. Moving the new version into place: ".into());
                cx.notify();
            });
            for (width, height) in [(1180., 760.), (760., 480.), (1920., 1080.)] {
                let whole = size(px(width), px(height));
                cx.simulate_resize(whole);
                let inside = Bounds::new(gpui::Point::default(), whole);
                let card = cx.debug_bounds("setup").unwrap();
                assert!(card.is_contained_within(&inside), "{ask:?}: {card:?}");
                for part in ["error", "yes", "no"] {
                    let part = cx.debug_bounds(part).unwrap();
                    assert!(part.is_contained_within(&card), "{ask:?}: {part:?}");
                }
            }
        }
    }

    /// Until what a click started is done.
    fn wait(opened: &Opened, cx: &mut VisualTestContext) {
        let start = std::time::Instant::now();
        while opened.view.read_with(cx, |view, _| view.busy) {
            assert!(start.elapsed().as_secs() < 5, "never finished");
            std::thread::sleep(std::time::Duration::from_millis(10));
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn the_settings_go_only_if_somebody_wants_that(cx: &mut TestAppContext) {
        let (opened, cx) = open(Ask::Remove, cx);
        let forget = |cx: &mut VisualTestContext| opened.view.read_with(cx, |v, _| v.forget);
        assert!(!forget(cx));
        cx.simulate_resize(size(px(760.), px(480.)));
        // Where the real mouse presses it in check-setup.ps1.
        let (switch, yes) = (cx.debug_bounds("forget"), cx.debug_bounds("yes"));
        let (switch, yes) = (switch.unwrap(), yes.unwrap().center());
        assert!(switch.contains(&gpui::point(yes.x, yes.y - px(64.))));
        click(cx, "forget");
        assert!(forget(cx));
        click(cx, "forget");
        assert!(!forget(cx));
    }

    #[gpui::test]
    fn no_is_asked_only_once(cx: &mut TestAppContext) {
        let (opened, cx) = open(Ask::Install { instead_of: None }, cx);
        assert!(!config::install_declined(opened.config.path()));
        click(cx, "no");
        assert_eq!(*opened.declined.lock().unwrap(), 1);
        assert!(config::install_declined(opened.config.path()));
    }

    #[gpui::test]
    fn what_goes_wrong_is_said_and_can_be_tried_again(cx: &mut TestAppContext) {
        let (opened, cx) = open(Ask::Install { instead_of: None }, cx);
        for _ in 0..2 {
            click(cx, "yes");
            wait(&opened, cx);
            let error = opened.view.read_with(cx, |view, _| view.error.clone());
            assert!(error.unwrap().starts_with("That didn't work. writing to"));
        }
        assert_eq!(*opened.declined.lock().unwrap(), 0);
        assert!(!config::install_declined(opened.config.path()));
    }
}
