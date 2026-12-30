//! The saved sign-in, so the app reopens straight into chat, and voice settings.
//!
//! Stored as JSON in the OS config folder (macOS: ~/Library/Application
//! Support/Nerve, Windows: %APPDATA%\Nerve, Linux: ~/.config/nerve).

use std::path::{Path, PathBuf};

use nerve_tls::Identity;
use nerve_voice::VoiceSettings;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSession {
    pub server: String,
    pub username: String,
    /// Absent after logging out: the server and name are remembered for
    /// the sign-in form, but nothing signs in automatically.
    pub token: Option<String>,
    /// Who the server has to be. Absent if it has a certificate from an
    /// authority, is on this computer, or was saved by an older version.
    #[serde(default)]
    pub identity: Option<Identity>,
}

const SESSION: &str = "session.json";
const VOICE: &str = "voice.json";
const NOT_INSTALLED: &str = "not-installed.txt";

pub fn default_dir() -> Option<PathBuf> {
    let base = dirs::config_dir()?;
    Some(if cfg!(target_os = "linux") {
        base.join("nerve")
    } else {
        base.join("Nerve")
    })
}

pub fn load(dir: &Path) -> Option<SavedSession> {
    load_json(dir, SESSION)
}

pub fn save(dir: &Path, session: &SavedSession) -> std::io::Result<()> {
    save_json(dir, SESSION, session)
}

/// Voice settings; the defaults when nothing (usable) is saved.
pub fn load_voice(dir: &Path) -> VoiceSettings {
    load_json(dir, VOICE).unwrap_or_default()
}

pub fn save_voice(dir: &Path, settings: &VoiceSettings) -> std::io::Result<()> {
    save_json(dir, VOICE, settings)
}

/// Whether somebody said that they don't want Nerve installed here.
pub fn install_declined(dir: &Path) -> bool {
    dir.join(NOT_INSTALLED).exists()
}

pub fn decline_install(dir: &Path) {
    let content = "Nerve doesn't ask to be installed while this file is here.\n";
    let written = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(dir.join(NOT_INSTALLED), content));
    if let Err(err) = written {
        log::warn!("Nerve will ask again whether to install it: {err}");
    }
}

/// Leave nothing of ours behind. What somebody else put there stays.
pub fn forget(dir: &Path) {
    let ours = [SESSION, VOICE, NOT_INSTALLED];
    for name in ours.into_iter().chain(crate::logging::FILES) {
        let _ = std::fs::remove_file(dir.join(name));
    }
    // Only if it's empty.
    let _ = std::fs::remove_dir(dir);
}

fn load_json<T: DeserializeOwned>(dir: &Path, name: &str) -> Option<T> {
    let text = std::fs::read_to_string(dir.join(name)).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_json(dir: &Path, name: &str, value: &impl Serialize) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    restrict(&tmp)?;
    std::fs::rename(tmp, dir.join(name))
}

/// The session file holds a login token: readable by this user only.
#[cfg(unix)]
fn restrict(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nerve_voice::NoiseSuppression;

    #[test]
    fn round_trip_and_private_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()), None);
        let session = SavedSession {
            server: "http://127.0.0.1:7878".into(),
            username: "ana".into(),
            token: Some("secret".into()),
            identity: "abcd-efgh-ijkl-mnop-qrst-uvwx".parse().ok(),
        };
        assert!(session.identity.is_some());
        save(dir.path(), &session).unwrap();
        assert_eq!(load(dir.path()), Some(session));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("session.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn only_what_is_ours_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join("Nerve");
        save_voice(&ours, &VoiceSettings::default()).unwrap();
        assert!(!install_declined(&ours));
        decline_install(&ours);
        assert!(install_declined(&ours));
        std::fs::write(ours.join("nerve.log"), "notes").unwrap();
        std::fs::write(ours.join("mine.txt"), "mine").unwrap();
        forget(&ours);
        let left: Vec<_> = std::fs::read_dir(&ours).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "{left:?}");

        std::fs::remove_file(ours.join("mine.txt")).unwrap();
        forget(&ours);
        assert!(!ours.exists());
        forget(&ours);
    }

    #[test]
    fn a_sign_in_from_an_older_version_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let old = r#"{"server":"http://192.168.10.3:7878","username":"ana","token":"t"}"#;
        std::fs::write(dir.path().join("session.json"), old).unwrap();
        let session = load(dir.path()).unwrap();
        assert_eq!(session.username, "ana");
        assert_eq!(session.identity, None);
    }

    #[test]
    fn voice_settings_survive_restarts_and_new_versions() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_voice(dir.path()), VoiceSettings::default());
        let mut settings = VoiceSettings {
            key: "F8".into(),
            ..Default::default()
        };
        settings.volumes.insert(7, 0.5);
        save_voice(dir.path(), &settings).unwrap();
        assert_eq!(load_voice(dir.path()), settings);
        // A file from an older version lacks newer fields.
        std::fs::write(dir.path().join("voice.json"), r#"{"key":"F9"}"#).unwrap();
        let loaded = load_voice(dir.path());
        assert_eq!(loaded.key, "F9");
        assert!(loaded.echo_cancellation);
        // Noise suppression was a switch once.
        for (saved, means) in [
            ("true", NoiseSuppression::Strong),
            ("false", NoiseSuppression::Off),
            (r#""standard""#, NoiseSuppression::Standard),
        ] {
            let json = format!(r#"{{"key":"F9","noise_suppression":{saved}}}"#);
            std::fs::write(dir.path().join("voice.json"), json).unwrap();
            let loaded = load_voice(dir.path());
            assert_eq!((&*loaded.key, loaded.noise_suppression), ("F9", means));
        }
    }

    #[test]
    fn garbage_file_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("session.json"), "not json").unwrap();
        assert_eq!(load(dir.path()), None);
    }
}
