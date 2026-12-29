//! The files of pictures in messages, in the folder `pictures` of the data
//! directory. What the database says about them is in `store.rs`; how they come
//! and go, in `api/pictures.rs`.
//!
//! A picture is in the database before its file is on the disk, and goes from
//! the disk after it's gone from the database. So however the server ends, no
//! file is left behind that nobody knows about.

use std::io::{Cursor, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use image::{ImageFormat, ImageReader};
use nerve_proto::{PICTURE_MAX_PIXELS, PICTURE_MAX_SIDE, PictureFormat};

use crate::pace::Pace;
use crate::{AppState, store};

pub const DEFAULT_GB: u32 = 5;
/// For everyone together, and only while somebody shares a screen.
pub const DEFAULT_MBIT: u32 = 16;

/// Pictures that were uploaded and never sent go after this long.
const WAITS_FOR: Duration = Duration::from_secs(3600);
const TIDY_EVERY: Duration = Duration::from_secs(600);

pub struct Pictures {
    folder: Option<PathBuf>,
    /// For all of them together, in bytes.
    pub(crate) room: u64,
    pub(crate) pace: Arc<Pace>,
}

/// Which file of a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Copy {
    /// As it was sent.
    Whole,
    /// For the chat, where there is one.
    Small,
}

impl Pictures {
    /// Take none. Only for tests: the server always has a folder.
    pub fn none() -> Self {
        Self {
            folder: None,
            room: 0,
            pace: Arc::new(Pace::new(DEFAULT_MBIT)),
        }
    }

    /// Keep them in `folder`, at most `room` bytes. While somebody shares a
    /// screen, they go out at no more than `mbit` Mbit/s altogether.
    pub fn of(folder: PathBuf, room: u64, mbit: u32) -> Self {
        Self {
            folder: Some(folder),
            room,
            pace: Arc::new(Pace::new(mbit)),
        }
    }

    pub(crate) fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }
}

/// `id` comes from the database, never from outside.
pub(crate) fn file(folder: &Path, id: &str, copy: Copy) -> PathBuf {
    match copy {
        Copy::Whole => folder.join(id),
        Copy::Small => folder.join(format!("{id}.small")),
    }
}

pub(crate) fn write(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let mut file = std::fs::File::create(path)?;
    file.write_all(content)?;
    // The message that shows it is just as safe from a power cut.
    file.sync_all()
}

/// What a file really is, whatever its name says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Look {
    pub format: PictureFormat,
    pub width: u32,
    pub height: u32,
    /// It may have more than one picture.
    pub moves: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unusable {
    NotAPicture,
    /// Few bytes can claim to be a huge picture, and use up everyone's memory.
    TooManyPixels,
}

/// Reads only the beginning: apps have to cope with a damaged rest anyway.
pub fn look(content: &[u8]) -> Result<Look, Unusable> {
    let not_a_picture = |_| Unusable::NotAPicture;
    let format = image::guess_format(content).map_err(not_a_picture)?;
    let known = match format {
        ImageFormat::Png => PictureFormat::Png,
        ImageFormat::Jpeg => PictureFormat::Jpeg,
        ImageFormat::WebP => PictureFormat::Webp,
        ImageFormat::Gif => PictureFormat::Gif,
        _ => return Err(Unusable::NotAPicture),
    };
    let (width, height) = ImageReader::with_format(Cursor::new(content), format)
        .into_dimensions()
        .map_err(not_a_picture)?;
    if width == 0 || height == 0 {
        return Err(Unusable::NotAPicture);
    }
    let pixels = u64::from(width) * u64::from(height);
    if width.max(height) > PICTURE_MAX_SIDE || pixels > PICTURE_MAX_PIXELS {
        return Err(Unusable::TooManyPixels);
    }
    let moves = match known {
        PictureFormat::Gif => true,
        // "RIFF", size, "WEBP", then "VP8X", its size, and one byte of marks.
        PictureFormat::Webp => {
            content.get(12..16) == Some(b"VP8X") && content.get(20).is_some_and(|m| m & 2 != 0)
        }
        PictureFormat::Png | PictureFormat::Jpeg => false,
    };
    Ok(Look {
        format: known,
        width,
        height,
        moves,
    })
}

/// Remove the files of pictures that aren't in the database any more, and
/// pictures that somebody uploaded but never sent.
pub async fn tidy(state: &AppState) -> anyhow::Result<()> {
    let Some(folder) = state.pictures.folder().map(Path::to_owned) else {
        return Ok(());
    };
    let too_old = store::now_ms() - WAITS_FOR.as_millis() as i64;
    let gone = state
        .db
        .call(move |c| store::pictures_to_remove(c, too_old))
        .await?;
    if gone.is_empty() {
        return Ok(());
    }
    let removed = tokio::task::spawn_blocking(move || {
        let mut removed = Vec::new();
        for id in gone {
            let files = [Copy::Whole, Copy::Small].map(|copy| file(&folder, &id, copy));
            let results = files.map(|f| match std::fs::remove_file(&f) {
                Err(err) if err.kind() != ErrorKind::NotFound => {
                    tracing::warn!("couldn't remove {}: {err}", f.display());
                    false
                }
                _ => true,
            });
            if results == [true, true] {
                removed.push(id);
            }
        }
        removed
    });
    let removed = removed.await.context("removing pictures")?;
    state
        .db
        .call(move |c| store::pictures_removed(c, &removed))
        .await
}

/// After something was deleted. If it doesn't work now, it will later.
pub async fn tidy_now(state: &AppState) {
    if let Err(err) = tidy(state).await {
        tracing::warn!("removing pictures: {err:#}");
    }
}

/// Again and again, for as long as the server runs.
pub async fn keep_tidy(state: AppState) {
    let mut every = tokio::time::interval(TIDY_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        tidy_now(&state).await;
    }
}
