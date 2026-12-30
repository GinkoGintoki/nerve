//! The Nerve desktop app. The non-UI parts live in this library so they can
//! be tested without a window; the binary (`main.rs`) adds the UI.

pub mod avatar;
pub mod client;
pub mod clipboard;
pub mod config;
pub mod logging;
pub mod outgoing;
pub mod pictures;
pub mod sounds;
pub mod state;
#[cfg(windows)]
pub mod uninstall;
pub mod updater;
pub mod voice;
