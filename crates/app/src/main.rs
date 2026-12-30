//! Nerve desktop app.
//!
//! ```sh
//! cargo run --release -p nerve-app            # opens the app
//! NERVE_CONFIG_DIR=/tmp/nerve-b cargo run -p nerve-app   # a second, separate sign-in
//! NERVE_SMOKE_TEST=5 cargo run -p nerve-app    # open, draw, stay 5 s, quit (used by CI)
//! nerve.exe --uninstall                        # only for one that 0.2.7 has installed
//! ```

// Release builds on Windows are GUI apps: no console window behind them.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod ui;

fn main() -> anyhow::Result<()> {
    // Asked by the version before this one, to see that this one starts here.
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("nerve {}", nerve_update::VERSION);
        return Ok(());
    }
    #[cfg(windows)]
    if std::env::args().nth(1).as_deref() == Some(nerve_app::uninstall::ARGUMENT) {
        return nerve_app::uninstall::run();
    }
    // First of all: it looks where this program's file is.
    let updater = nerve_app::updater::Updater::of_this_app();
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
    // Includes GPUI's own troubles, e.g. with the graphics card.
    nerve_app::logging::start(&config_dir);
    ui::run(runtime.handle().clone(), config_dir, updater, smoke);
    drop(runtime);
    Ok(())
}
