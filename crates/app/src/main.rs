//! Nerve desktop app.
//!
//! ```sh
//! cargo run --release -p nerve-app            # opens the app
//! NERVE_CONFIG_DIR=/tmp/nerve-b cargo run -p nerve-app   # a second, separate sign-in
//! NERVE_SMOKE_TEST=5 cargo run -p nerve-app    # open, draw, stay 5 s, quit (used by CI)
//! nerve.exe --uninstall [--quiet]              # Windows does this
//! ```
//!
//! A release asks at its first start whether to install it (Windows only).
//! `NERVE_OFFER_INSTALL=1` makes any build do that, for CI.

// Release builds on Windows are GUI apps: no console window behind them.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod ui;

use nerve_setup::{Home, Start};
use nerve_update::{Program, start_again};
use ui::{Ask, Setup};

fn main() -> anyhow::Result<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let says = |n: usize, what: &str| arguments.get(n).is_some_and(|said| said == what);
    // Asked by the version before this one, to see that this one starts here.
    if says(0, "--version") {
        println!("nerve {}", nerve_update::VERSION);
        return Ok(());
    }
    let removing = says(0, nerve_setup::REMOVE);
    if removing && says(1, nerve_setup::QUIET) {
        return Home::of_this_user().map_or(Ok(()), |home| home.remove());
    }
    // First of all: it looks where this program's file is.
    let updater = nerve_app::updater::Updater::of_this_app();
    let program = Program::running();
    nerve_update::wait_for_previous();
    // Networking runs on a small Tokio runtime; the UI has its own executor.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("nerve-net")
        .enable_all()
        .build()?;
    // Smoke test: prove the app can open its window and draw on this
    // machine, then quit. Uses an empty config so it shows the sign-in screen.
    let smoke = std::env::var("NERVE_SMOKE_TEST")
        .ok()
        .map(|s| std::time::Duration::from_secs(s.parse().unwrap_or(2)));
    let config_dir = if smoke.is_some() {
        std::env::temp_dir().join(format!("nerve-smoke-{}", std::process::id()))
    } else {
        std::env::var_os("NERVE_CONFIG_DIR")
            .map(std::path::PathBuf::from)
            .or_else(nerve_app::config::default_dir)
            .ok_or_else(|| anyhow::anyhow!("no config folder on this system"))?
    };
    let (setup, ask) = if removing {
        // No notes in the folder: that goes, too, if somebody wants it to.
        nerve_app::logging::to_terminal();
        (this_setup(program, true), Some(Ask::Remove))
    } else {
        // A folder of its own means that it's a second one, for trying things.
        let ordinary = smoke.is_none() && std::env::var_os("NERVE_CONFIG_DIR").is_none();
        let setup = ordinary.then(|| this_setup(program, false)).flatten();
        let ask = match &setup {
            Some(setup) => match what_to_do(setup, &config_dir) {
                Go::On(ask) => ask,
                Go::Away => return Ok(()),
            },
            None => None,
        };
        // Includes GPUI's own troubles, e.g. with the graphics card.
        nerve_app::logging::start(&config_dir);
        (setup, ask)
    };
    if removing && setup.is_none() {
        return Ok(());
    }
    let runtime_handle = runtime.handle().clone();
    ui::run(runtime_handle, config_dir, updater, setup, ask, smoke);
    drop(runtime);
    Ok(())
}

/// None if this isn't one to install: only releases are, and only on Windows.
fn this_setup(program: std::io::Result<Program>, removing: bool) -> Option<Setup> {
    let any = removing || std::env::var_os("NERVE_OFFER_INSTALL").is_some();
    let version = if any {
        nerve_update::VERSION
    } else {
        nerve_update::RELEASE?
    };
    Some(Setup {
        home: Home::of_this_user()?,
        program: program.ok()?,
        version: version.parse().ok()?,
    })
}

enum Go {
    /// Open the window, perhaps with a question.
    On(Option<Ask>),
    /// Another Nerve is there instead.
    Away,
}

fn what_to_do(setup: &Setup, config_dir: &std::path::Path) -> Go {
    let Setup {
        home,
        program,
        version,
    } = setup;
    if home.program().is(program) {
        // Two at once would write the same settings, and talk over each other.
        if home.show_open_one() {
            return Go::Away;
        }
        let (home, version) = (home.clone(), version.clone());
        std::thread::spawn(move || home.keep_up(&version));
        return Go::On(None);
    }
    let declined = nerve_app::config::install_declined(config_dir);
    match home.start(program, version, declined) {
        Start::Open => Go::On(None),
        Start::Offer { instead_of } => Go::On(Some(Ask::Install { instead_of })),
        Start::OpenInstalled => {
            if home.show_open_one() || start_again(&home.program()).is_ok() {
                Go::Away
            } else {
                Go::On(None)
            }
        }
    }
}
