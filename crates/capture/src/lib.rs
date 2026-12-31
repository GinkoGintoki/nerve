//! What the computer plays and shows, where WebRTC's own capture falls short:
//! it records no sound at all, and on macOS the picture and its sound come
//! from one place. Also encodes pictures on Windows' graphics cards, which
//! WebRTC doesn't do.

mod blocks;
pub mod encoder;
#[cfg(any(windows, test))]
mod h264;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
pub mod mac;
#[cfg(windows)]
mod program;
pub mod screen;
pub mod sound;
#[cfg(windows)]
mod together;
#[cfg(windows)]
mod windows;

/// Sound is recorded at 48 kHz, in stereo.
pub const RATE: u32 = 48_000;
/// Samples in 10 ms: 480 left/right pairs.
pub const BLOCK: usize = 960;
