//! Nerve desktop app.
//!
//! ```sh
//! cargo run --release -p nerve-app            # opens the app
//! NERVE_CONFIG_DIR=/tmp/nerve-b cargo run -p nerve-app   # a second, separate sign-in
//! ```

mod ui;

fn main() -> anyhow::Result<()> {
    // Networking runs on a small Tokio runtime; the UI has its own executor.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("nerve-net")
        .enable_all()
        .build()?;
    let config_dir = std::env::var_os("NERVE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(nerve_app::config::default_dir)
        .ok_or_else(|| anyhow::anyhow!("no config folder on this system"))?;
    ui::run(runtime.handle().clone(), config_dir);
    drop(runtime);
    Ok(())
}
