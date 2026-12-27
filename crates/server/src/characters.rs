//! The server's own set of pictures for people who haven't chosen one:
//! whatever its owner has put into a folder.

use std::io::{BufReader, Cursor};
use std::path::{Path, PathBuf};

use anyhow::Context;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use nerve_proto::AVATAR_SIZE;

use crate::api::avatars::name_of;

/// A picture in the size and format of those that people choose themselves,
/// with its name for [`nerve_proto::User::avatar`].
pub struct Character {
    pub name: String,
    pub picture: Vec<u8>,
}

/// Every picture in the folder, in the order of the files' names. What isn't
/// a picture is left out, and no folder is the same as an empty one.
pub fn of(folder: &Path) -> Vec<Character> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
        .iter()
        .filter_map(|file| match middle_of(file) {
            Ok(picture) => Some(Character {
                name: name_of(&picture),
                picture,
            }),
            Err(err) => {
                tracing::warn!("no character from {}: {err:#}", file.display());
                None
            }
        })
        .collect()
}

/// The middle of a picture of any size, as the app does it for people's own.
fn middle_of(file: &Path) -> anyhow::Result<Vec<u8>> {
    let file = std::fs::File::open(file).context("opening it")?;
    let mut decoder = ImageReader::new(BufReader::new(file))
        .with_guessed_format()?
        .into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut picture = DynamicImage::from_decoder(decoder)?;
    picture.apply_orientation(orientation);
    let picture = picture.resize_to_fill(AVATAR_SIZE, AVATAR_SIZE, FilterType::Lanczos3);

    let mut packed = Vec::new();
    let rgba = picture.to_rgba8();
    if rgba.pixels().all(|p| p.0[3] == 255) {
        let encoder = JpegEncoder::new_with_quality(&mut packed, 90);
        picture.to_rgb8().write_with_encoder(encoder)?;
    } else {
        rgba.write_to(&mut Cursor::new(&mut packed), ImageFormat::Png)?;
    }
    Ok(packed)
}
