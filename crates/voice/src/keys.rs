//! Push-to-talk keys that work while another program, such as a game, is in
//! front. The key's state is read, never taken: the game still gets it.
//!
//! - Windows: always works, also with the side mouse buttons.
//! - macOS: needs the Accessibility permission; macOS asks on first use.
//! - Linux: works on X11. Wayland hides other windows' keys from everyone.
//!
//! Where it doesn't work, the app reports the key itself while its own window
//! is in front (`Engine::set_key_held`).

use std::time::{Duration, Instant};

use device_query::{DeviceQuery, DeviceState, Keycode};

/// A key name such as `F8`, `LControl`, `V` or `Mouse4`, as stored in settings.
pub type Key = String;

/// Reads keys system-wide. Lives on the thread that made it.
pub struct KeyReader {
    device: Option<DeviceState>,
    next_try: Instant,
}

impl KeyReader {
    /// On macOS this may show the system's permission question.
    pub fn new() -> Self {
        Self {
            device: DeviceState::checked_new(),
            next_try: Instant::now(),
        }
    }

    /// Like `new`, but never bothers the user with a permission question.
    pub fn without_asking() -> Self {
        #[cfg(target_os = "macos")]
        if !macos_accessibility_client::accessibility::application_is_trusted() {
            return Self {
                device: None,
                next_try: Instant::now(),
            };
        }
        Self::new()
    }

    /// Whether keys pressed in other programs can be seen at all.
    pub fn works(&self) -> bool {
        self.device.is_some()
    }

    /// The keys held right now.
    pub fn held(&mut self) -> Vec<Key> {
        self.retry();
        let Some(device) = &self.device else {
            return Vec::new();
        };
        let mut keys: Vec<Key> = device.get_keys().iter().map(Keycode::to_string).collect();
        if cfg!(target_os = "windows") {
            // The other systems number or hide the side buttons.
            let buttons = device.get_mouse().button_pressed;
            for button in [4, 5] {
                if buttons.get(button) == Some(&true) {
                    keys.push(format!("Mouse{button}"));
                }
            }
        }
        keys
    }

    /// Notice a macOS permission granted later, without asking again.
    fn retry(&mut self) {
        if self.device.is_some() || Instant::now() < self.next_try {
            return;
        }
        self.next_try = Instant::now() + Duration::from_secs(2);
        #[cfg(target_os = "macos")]
        if macos_accessibility_client::accessibility::application_is_trusted() {
            self.device = DeviceState::checked_new();
        }
    }
}

impl Default for KeyReader {
    fn default() -> Self {
        Self::new()
    }
}

/// What to tell someone choosing push-to-talk on this computer, if anything.
pub fn advice() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        #[cfg(target_os = "macos")]
        if !macos_accessibility_client::accessibility::application_is_trusted() {
            return Some(
                "To talk while another app is in front, allow Nerve (or the Terminal that \
                 started it) in System Settings → Privacy & Security → Accessibility.",
            );
        }
        None
    } else if cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some() {
        Some(
            "Wayland hides keys from other programs. Push-to-talk works while Nerve is in \
             front, and may work in games that run through XWayland.",
        )
    } else {
        None
    }
}

/// A key's name for people: `LControl` → `Left Ctrl`, `Key1` → `1`.
pub fn label(key: &str) -> String {
    let digit = key.strip_prefix("Key").filter(|d| d.len() == 1);
    if let Some(digit) = digit {
        return digit.to_owned();
    }
    let name = match key {
        "LControl" => "Left Ctrl",
        "RControl" => "Right Ctrl",
        "LShift" => "Left Shift",
        "RShift" => "Right Shift",
        "LAlt" => "Left Alt",
        "RAlt" => "Right Alt",
        "LOption" => "Left Option",
        "ROption" => "Right Option",
        "LMeta" | "Command" => "Left Cmd/Win",
        "RMeta" | "RCommand" => "Right Cmd/Win",
        "Grave" => "`",
        "Mouse4" => "Mouse back",
        "Mouse5" => "Mouse forward",
        other => other,
    };
    name.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(label("LControl"), "Left Ctrl");
        assert_eq!(label("Key1"), "1");
        assert_eq!(label("F8"), "F8");
        assert_eq!(label("V"), "V");
    }
}
