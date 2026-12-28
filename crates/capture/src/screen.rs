//! What WebRTC's screen capture needs from the system but doesn't see to
//! itself. Only Windows needs any of it.

#[cfg(windows)]
use windows as system;

#[cfg(not(windows))]
mod system {
    pub fn prepare_thread() {}

    pub fn hurry() {}

    pub fn window_exists(_id: u64) -> Option<bool> {
        None
    }

    pub fn is_modern() -> Option<bool> {
        None
    }
}

/// To be called on each thread that lists or captures, before anything else.
///
/// Windows: WebRTC looks for the modern capture (Windows Graphics Capture)
/// through COM. On a thread that hasn't joined COM it finds nothing, says
/// nothing, and takes the one from the nineties: 20 ms instead of 4 for a
/// window of 2560x1392, and 30 next to a game. Also puts the thread before
/// those of a game, which may well keep every core busy.
pub fn prepare_thread() {
    system::prepare_thread();
}

/// Puts this thread before those of a game. For work that is short and mustn't
/// wait: pictures come every 16 ms, sound from the microphone every 10.
pub fn hurry() {
    system::hurry();
}

/// Whether the window with this number is still open. `None`: this system
/// doesn't tell. WebRTC doesn't notice either: it repeats the last picture.
pub fn window_exists(id: u64) -> Option<bool> {
    system::window_exists(id)
}

/// Whether the modern capture is in use, once there was a picture. `None`:
/// this system has only one.
pub fn is_modern() -> Option<bool> {
    system::is_modern()
}

#[cfg(windows)]
pub(crate) mod windows {
    #![allow(unsafe_code)]

    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;
    use windows::core::w;

    pub fn prepare_thread() {
        join_com();
        hurry();
    }

    pub(crate) fn join_com() {
        // Fails only if this thread already has another mode, which is fine.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    }

    pub fn hurry() {
        if let Err(err) = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) }
        {
            log::info!("Windows doesn't put a thread first: {}", err.message());
        }
    }

    pub fn window_exists(id: u64) -> Option<bool> {
        Some(unsafe { IsWindow(Some(HWND(id as usize as *mut _))) }.as_bool())
    }

    pub fn is_modern() -> Option<bool> {
        // Loaded by whoever uses it, and by nobody else.
        Some(unsafe { GetModuleHandleW(w!("GraphicsCapture.dll")) }.is_ok())
    }
}
