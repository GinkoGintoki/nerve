//! Pictures people choose for themselves: from any photo on this computer to
//! the small square that goes to the server, and back. No UI.

use std::io::{BufRead, BufReader, Cursor, Seek};
use std::path::Path;

use anyhow::{Context, bail};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage};
use nerve_proto::AVATAR_SIZE;

/// No photo is bigger than this; it's more likely the wrong file.
pub(crate) const LARGEST_FILE: u64 = 50 * 1024 * 1024;
/// Enough for photos of 100 megapixels.
pub(crate) const MOST_MEMORY: u64 = 512 * 1024 * 1024;

/// The middle of a picture file, in the size and format the server takes. Of
/// an animation, that's its first moment.
pub fn from_file(path: &Path) -> anyhow::Result<Vec<u8>> {
    let file = std::fs::File::open(path).context("The file can't be opened")?;
    let size = file.metadata().context("The file can't be read")?.len();
    if size > LARGEST_FILE {
        bail!("The file is too big: {} MB", size / 1024 / 1024);
    }
    let picture = open(BufReader::new(file), MOST_MEMORY)
        .inspect_err(|err| log::info!("not a picture: {err:#}"))
        .map_err(|_| {
            anyhow::anyhow!("Nerve can't read this file. PNG, JPEG, WebP, GIF and BMP work")
        })?;
    pack(&picture.resize_to_fill(AVATAR_SIZE, AVATAR_SIZE, FilterType::Lanczos3))
}

/// What another person's app has sent through the server.
pub fn unpack(picture: &[u8]) -> anyhow::Result<RgbaImage> {
    let picture = open(Cursor::new(picture), 16 * 1024 * 1024)?;
    if (picture.width(), picture.height()) != (AVATAR_SIZE, AVATAR_SIZE) {
        bail!("wrong size");
    }
    Ok(picture.into_rgba8())
}

/// Any picture, upright. Of an animation, its first moment.
pub(crate) fn open(file: impl BufRead + Seek, memory: u64) -> anyhow::Result<DynamicImage> {
    let mut reader = ImageReader::new(file).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(memory);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    // Phones store photos lying on their side, with a note how to turn them.
    let orientation = decoder.orientation()?;
    let mut picture = DynamicImage::from_decoder(decoder)?;
    picture.apply_orientation(orientation);
    Ok(picture)
}

/// JPEG, which is much smaller for photos, unless something is see-through.
fn pack(picture: &DynamicImage) -> anyhow::Result<Vec<u8>> {
    let mut packed = Vec::new();
    let rgba = picture.to_rgba8();
    if rgba.pixels().all(|p| p.0[3] == 255) {
        picture
            .to_rgb8()
            .write_with_encoder(JpegEncoder::new_with_quality(&mut packed, 90))?;
    } else {
        rgba.write_to(&mut Cursor::new(&mut packed), ImageFormat::Png)?;
    }
    Ok(packed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage, Rgba};
    use nerve_proto::AVATAR_MAX_BYTES;

    /// 900×600: a red left third, a green middle and a blue right third.
    fn stripes() -> RgbImage {
        RgbImage::from_fn(900, 600, |x, _| {
            let mut color = [20; 3];
            color[(x / 300) as usize] = 220;
            Rgb(color)
        })
    }

    fn saved(picture: impl Into<DynamicImage>, format: ImageFormat) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        let picture = picture.into();
        picture.save_with_format(file.path(), format).unwrap();
        file
    }

    #[test]
    fn the_middle_of_every_kind_of_picture_is_taken() {
        for format in [
            ImageFormat::Png,
            ImageFormat::Jpeg,
            ImageFormat::WebP,
            ImageFormat::Gif,
            ImageFormat::Bmp,
        ] {
            // The name doesn't matter: temporary files have no ending.
            let file = saved(stripes(), format);
            let picture = unpack(&from_file(file.path()).unwrap()).unwrap();
            assert_eq!(picture.dimensions(), (AVATAR_SIZE, AVATAR_SIZE));
            // 150 of 600 pixels are left of the green stripe.
            let middle = AVATAR_SIZE / 2;
            for (x, main) in [(10, 0), (middle, 1), (AVATAR_SIZE - 10, 2)] {
                let color = picture.get_pixel(x, middle).0;
                let brightest = (0..3).max_by_key(|c| color[*c]).unwrap();
                assert_eq!(brightest, main, "{format:?} at {x}: {color:?}");
            }
        }
    }

    #[test]
    fn see_through_stays_see_through() {
        let hole = RgbaImage::from_fn(300, 300, |x, y| {
            let inside = (100..200).contains(&x) && (100..200).contains(&y);
            Rgba([200, 30, 30, if inside { 0 } else { 255 }])
        });
        let packed = from_file(saved(hole, ImageFormat::Png).path()).unwrap();
        let picture = unpack(&packed).unwrap();
        let middle = AVATAR_SIZE / 2;
        assert_eq!(picture.get_pixel(middle, middle).0[3], 0);
        assert_eq!(picture.get_pixel(5, 5).0[3], 255);
    }

    #[test]
    fn the_worst_picture_still_fits() {
        // Pure noise can't be packed.
        let mut seed = 1u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        };
        for see_through in [false, true] {
            let noise = RgbaImage::from_fn(AVATAR_SIZE, AVATAR_SIZE, |_, _| {
                let alpha = if see_through { next() } else { 255 };
                Rgba([next(), next(), next(), alpha])
            });
            let packed = from_file(saved(noise, ImageFormat::Png).path()).unwrap();
            println!("noise: {} KB", packed.len() / 1024);
            assert!(packed.len() <= AVATAR_MAX_BYTES, "{}", packed.len());
        }
    }

    #[test]
    fn photos_from_phones_stand_upright() {
        // Lying on its side: what belongs to the top is on the left.
        let lying = RgbImage::from_fn(600, 600, |x, _| Rgb([if x < 300 { 230 } else { 10 }; 3]));
        let mut jpeg = Vec::new();
        let encoder = JpegEncoder::new_with_quality(&mut jpeg, 95);
        lying.write_with_encoder(encoder).unwrap();
        // An Exif note, "turn it by 90° clockwise", right behind the start mark.
        let mut exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0".to_vec();
        exif.extend([0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0]);
        let mut note = vec![0xff, 0xe1];
        note.extend((exif.len() as u16 + 2).to_be_bytes());
        note.extend(exif);
        jpeg.splice(2..2, note);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), jpeg).unwrap();

        let picture = unpack(&from_file(file.path()).unwrap()).unwrap();
        let light = |x, y| picture.get_pixel(x, y).0[0] > 128;
        let far = AVATAR_SIZE - 20;
        assert!(light(20, 20) && light(far, 20), "the light half isn't up");
        assert!(!light(20, far) && !light(far, far));
    }

    #[test]
    fn other_files_are_refused_in_plain_words() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "shopping list").unwrap();
        let problem = from_file(file.path()).unwrap_err().to_string();
        assert!(problem.contains("PNG, JPEG"), "{problem}");
        let problem = from_file(Path::new("/no/such/file")).unwrap_err();
        assert_eq!(problem.to_string(), "The file can't be opened");
        assert!(unpack(b"\x89PNG\r\n\x1a\n and then nothing").is_err());
    }
}
