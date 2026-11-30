//! The saved sign-in, so the app reopens straight into chat.
//!
//! Stored as JSON in the OS config folder (macOS: ~/Library/Application
//! Support/Nerve, Windows: %APPDATA%\Nerve, Linux: ~/.config/nerve).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSession {
    pub server: String,
    pub username: String,
    /// Absent after logging out: the server and name are remembered for
    /// the sign-in form, but nothing signs in automatically.
    pub token: Option<String>,
}

pub fn default_dir() -> Option<PathBuf> {
    let base = dirs::config_dir()?;
    Some(if cfg!(target_os = "linux") {
        base.join("nerve")
    } else {
        base.join("Nerve")
    })
}

pub fn load(dir: &Path) -> Option<SavedSession> {
    let text = std::fs::read_to_string(dir.join("session.json")).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save(dir: &Path, session: &SavedSession) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("session.json");
    let tmp = dir.join("session.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(session)?)?;
    restrict(&tmp)?;
    std::fs::rename(tmp, path)
}

/// The file holds a login token: readable by this user only.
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

    #[test]
    fn round_trip_and_private_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()), None);
        let session = SavedSession {
            server: "http://127.0.0.1:7878".into(),
            username: "ana".into(),
            token: Some("secret".into()),
        };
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
    fn garbage_file_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("session.json"), "not json").unwrap();
        assert_eq!(load(dir.path()), None);
    }
}
