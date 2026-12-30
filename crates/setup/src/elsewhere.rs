//! Where nothing can be installed: there are no [`places`] for it, and so
//! nothing below is ever used.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::bail;

pub struct Places {
    pub programs: PathBuf,
    pub start_menu: Option<PathBuf>,
    pub desktop: Option<PathBuf>,
}

pub fn places() -> Option<Places> {
    None
}

pub fn make_shortcut(_at: &Path, _to: &Path) -> anyhow::Result<()> {
    bail!("only on Windows")
}

pub fn write_entry(
    _entry: &str,
    _texts: &[(&str, &str)],
    _numbers: &[(&str, u32)],
) -> anyhow::Result<()> {
    bail!("only on Windows")
}

pub fn entry_version(_entry: &str) -> Option<String> {
    None
}

pub fn remove_entry(_entry: &str) -> anyhow::Result<()> {
    bail!("only on Windows")
}

pub fn close_others(_folder: &Path, _within: Duration) -> bool {
    true
}

pub fn show_other(_folder: &Path) -> bool {
    false
}

pub fn delete_soon(_folder: &Path, _file: &str) -> anyhow::Result<()> {
    bail!("only on Windows")
}
