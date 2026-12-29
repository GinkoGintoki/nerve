//! Pictures in messages: from any file to what goes to the server, and from
//! what comes back to pixels. No UI.

use std::io::{BufReader, Cursor};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::codecs::bmp::{BmpDecoder, BmpEncoder};
use image::codecs::gif::GifDecoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::webp::WebPDecoder;
use image::{AnimationDecoder, DynamicImage, Frame, ImageDecoder, ImageFormat, Limits, RgbaImage};
use nerve_proto::{
    PICTURE_MAX_BYTES, PICTURE_MAX_PIXELS, PICTURE_MAX_SIDE, PictureFormat,
    SMALL_PICTURE_MAX_BYTES, SMALL_PICTURE_SIDE,
};

use crate::avatar::{LARGEST_FILE, MOST_MEMORY, open};
use crate::clipboard::Found;

/// Larger ones are made smaller before they're sent: that's a whole 4K screen.
const MOST_PIXELS: u32 = 3840 * 2160;
/// A screenshot of a page or a program is smaller than this without any loss.
/// One of a game would have several MB, so it becomes a JPEG.
const LOSSLESS_UP_TO: usize = 1_500_000;
const SMALL_LOSSLESS_UP_TO: usize = 150_000;
/// A picture with fewer bytes needs no smaller copy if it isn't too large.
const SMALL_ENOUGH: usize = 200_000;
/// What's shown until the server has the picture.
const PREVIEW: u32 = 440;
/// Enough for the largest picture that the server takes.
const MEMORY_TO_SHOW: u64 = 256 * 1024 * 1024;

/// A picture that's ready to be sent.
pub struct Prepared {
    pub name: String,
    pub format: PictureFormat,
    pub content: Arc<[u8]>,
    /// For the chat.
    pub small: Option<Arc<[u8]>>,
    pub width: u32,
    pub height: u32,
    pub moves: bool,
    pub preview: RgbaImage,
}

impl Prepared {
    pub fn from_file(path: &Path) -> anyhow::Result<Self> {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let file = std::fs::File::open(path).with_context(|| format!("{name} can't be opened"))?;
        let about = file.metadata().context("The file can't be read")?;
        ensure!(about.is_file(), "{name} isn't a picture");
        let size = about.len();
        if size > LARGEST_FILE {
            bail!("{name} is too big: {} MB", size / 1024 / 1024);
        }
        let content = std::fs::read(path).with_context(|| format!("{name} can't be read"))?;
        Self::new(&name, content)
    }

    /// Not for [`Found::Files`].
    pub fn from_clipboard(found: Found) -> anyhow::Result<Self> {
        match found {
            Found::Files(_) => bail!("That's not a picture"),
            Found::Picture(content) => Self::new("picture", content),
            Found::Bitmap(content) => {
                let picture = BmpDecoder::new_without_file_header(Cursor::new(content))
                    .and_then(DynamicImage::from_decoder)
                    .context("Nerve can't read that picture")?;
                Self::still("picture", picture, true, None)
            }
        }
    }

    pub fn new(name: &str, content: Vec<u8>) -> anyhow::Result<Self> {
        let unknown = || {
            anyhow::anyhow!("Nerve can't show {name}. PNG, JPEG, WebP, GIF and BMP pictures work")
        };
        let format = image::guess_format(&content).map_err(|_| unknown())?;
        if format == ImageFormat::Gif || format == ImageFormat::WebP && webp_moves(&content) {
            return Self::moving(name, content, format);
        }
        let decoded = open(BufReader::new(Cursor::new(&content)), MOST_MEMORY)
            .inspect_err(|err| log::info!("not a picture: {err:#}"));
        let picture = decoded.map_err(|_| unknown())?;
        let lossless = matches!(format, ImageFormat::Png | ImageFormat::Bmp);
        Self::still(name, picture, lossless, colors(&content, format))
    }

    /// Animations go as they are: making them smaller would take a while and
    /// look worse.
    fn moving(name: &str, content: Vec<u8>, format: ImageFormat) -> anyhow::Result<Self> {
        let most = PICTURE_MAX_BYTES / 1024 / 1024;
        if content.len() > PICTURE_MAX_BYTES {
            let size = content.len().div_ceil(1024 * 1024);
            bail!("{name} is too big: {size} MB. Animations can have at most {most} MB");
        }
        let content: Arc<[u8]> = content.into();
        let first = moments(content.clone(), format)
            .and_then(|mut m| m.next().context("it's empty")?)
            .inspect_err(|err| log::info!("not an animation: {err:#}"));
        let first = first
            .map_err(|_| anyhow::anyhow!("{name} is damaged"))?
            .into_buffer();
        let (width, height) = first.dimensions();
        let (known, ending) = match format {
            ImageFormat::Gif => (PictureFormat::Gif, "gif"),
            _ => (PictureFormat::Webp, "webp"),
        };
        Ok(Self {
            name: renamed(name, ending),
            format: known,
            content,
            small: None,
            width,
            height,
            moves: true,
            preview: shrunk(first, PREVIEW, PREVIEW),
        })
    }

    /// Packed anew, so nothing comes along that the picture doesn't show, such
    /// as where it was taken.
    fn still(
        name: &str,
        picture: DynamicImage,
        lossless: bool,
        colors: Option<Vec<u8>>,
    ) -> anyhow::Result<Self> {
        let mut picture = picture.into_rgba8();
        let solid = picture.pixels().all(|p| p.0[3] == 255);
        let pixels = u64::from(picture.width()) * u64::from(picture.height());
        let too_many = pixels > u64::from(MOST_PIXELS);
        if too_many || picture.width().max(picture.height()) > PICTURE_MAX_SIDE {
            let by = (f64::from(MOST_PIXELS) / pixels as f64).sqrt().min(1.);
            let side = |s: u32| ((f64::from(s) * by) as u32).clamp(1, PICTURE_MAX_SIDE);
            let (width, height) = picture.dimensions();
            let (width, height) = fit(width, height, side(width), side(height));
            picture = resized(&picture, width, height, FilterType::Lanczos3);
        }
        // Three numbers for each point, unless something is see-through.
        let ready = |picture: &RgbaImage| match DynamicImage::from(picture.clone()) {
            picture if solid => DynamicImage::from(picture.into_rgb8()),
            picture => picture,
        };
        let colors = colors.as_deref();
        let whole = ready(&picture);
        let (mut format, mut content) = pack(&whole, solid, lossless, LOSSLESS_UP_TO, 90, colors)?;
        if content.len() > PICTURE_MAX_BYTES && solid {
            (format, content) = pack(&whole, solid, false, 0, 75, colors)?;
        }
        if content.len() > PICTURE_MAX_BYTES {
            bail!("{name} is too big, even packed");
        }

        let (width, height) = (picture.width(), picture.height());
        let large = width.max(height) > SMALL_PICTURE_SIDE;
        let small = if large || content.len() > SMALL_ENOUGH {
            let (width, height) = fit(width, height, SMALL_PICTURE_SIDE, SMALL_PICTURE_SIDE);
            let small = if large {
                ready(&resized(&picture, width, height, FilterType::Lanczos3))
            } else {
                whole
            };
            let (_, packed) = pack(&small, solid, lossless, SMALL_LOSSLESS_UP_TO, 82, colors)?;
            let helps = packed.len() < content.len() && packed.len() <= SMALL_PICTURE_MAX_BYTES;
            helps.then_some(packed)
        } else {
            None
        };
        let ending = match format {
            PictureFormat::Png => "png",
            _ => "jpg",
        };
        Ok(Self {
            name: renamed(name, ending),
            format,
            content: content.into(),
            small: small.map(Into::into),
            width,
            height,
            moves: false,
            preview: shrunk(picture, PREVIEW, PREVIEW),
        })
    }

    /// Everything that has to go to the server.
    pub fn size(&self) -> usize {
        self.content.len() + self.small.as_ref().map_or(0, |s| s.len())
    }
}

/// What it was called, with the ending of what it is now.
fn renamed(name: &str, ending: &str) -> String {
    let stem = match name.rsplit_once('.') {
        Some((stem, old)) if !stem.is_empty() && old.len() <= 5 => stem,
        _ => name,
    };
    format!("{stem}.{ending}")
}

/// Which shades of color the numbers mean, if the file says so.
fn colors(content: &[u8], format: ImageFormat) -> Option<Vec<u8>> {
    let mut reader = image::ImageReader::with_format(Cursor::new(content), format);
    reader.limits(Limits::default());
    reader.into_decoder().ok()?.icc_profile().ok()?
}

/// PNG if something is see-through, or if the picture has no losses yet and
/// is small that way; otherwise JPEG.
fn pack(
    picture: &DynamicImage,
    solid: bool,
    lossless: bool,
    up_to: usize,
    quality: u8,
    colors: Option<&[u8]>,
) -> anyhow::Result<(PictureFormat, Vec<u8>)> {
    if !solid || lossless {
        let mut packed = Vec::new();
        let mut encoder = image::codecs::png::PngEncoder::new(&mut packed);
        if let Some(colors) = colors {
            let _ = image::ImageEncoder::set_icc_profile(&mut encoder, colors.to_vec());
        }
        picture.write_with_encoder(encoder)?;
        if !solid || packed.len() <= up_to {
            return Ok((PictureFormat::Png, packed));
        }
    }
    let mut packed = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut packed, quality);
    if let Some(colors) = colors {
        let _ = image::ImageEncoder::set_icc_profile(&mut encoder, colors.to_vec());
    }
    picture.write_with_encoder(encoder)?;
    Ok((PictureFormat::Jpeg, packed))
}

/// As it is if it already fits.
fn shrunk(picture: RgbaImage, width: u32, height: u32) -> RgbaImage {
    if picture.width() <= width && picture.height() <= height {
        return picture;
    }
    let (width, height) = fit(picture.width(), picture.height(), width, height);
    resized(&picture, width, height, FilterType::Bilinear)
}

/// In exactly this size. An animation needs it for each of its pictures, so
/// it's not the `image` crate that does it: that one takes ten times as long.
fn resized(picture: &RgbaImage, width: u32, height: u32, filter: FilterType) -> RgbaImage {
    let kind = PixelType::U8x4;
    let from = ImageRef::new(picture.width(), picture.height(), picture.as_raw(), kind)
        .expect("a pixel has four bytes");
    let mut to = Image::new(width, height, kind);
    let how = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(filter));
    Resizer::new()
        .resize(&from, &mut to, &how)
        .expect("both have the same kind of pixels");
    RgbaImage::from_raw(width, height, to.into_vec()).expect("a pixel has four bytes")
}

/// How large a picture is where it has at most so much space. It's never made
/// larger.
pub fn fit(width: u32, height: u32, most_width: u32, most_height: u32) -> (u32, u32) {
    let (w, h) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let by = (f64::from(most_width) / w)
        .min(f64::from(most_height) / h)
        .min(1.);
    let side = |s: f64| ((s * by).round() as u32).max(1);
    (side(w), side(h))
}

/// GPUI wants blue first.
pub fn blue_first(mut picture: RgbaImage) -> RgbaImage {
    for pixel in picture.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    picture
}

/// What came from the server, in exactly this size or as large as it is, blue
/// first. The graphics card alone would make a smaller one look ragged.
pub fn unpack(content: &[u8], width: u32, height: u32) -> anyhow::Result<RgbaImage> {
    let picture = open(Cursor::new(content), MEMORY_TO_SHOW)?.into_rgba8();
    let picture = if picture.width() > width || picture.height() > height {
        resized(
            &picture,
            width.max(1),
            height.max(1),
            FilterType::CatmullRom,
        )
    } else {
        picture
    };
    Ok(blue_first(picture))
}

/// Any picture (of an animation, its first moment) for other programs: as a
/// PNG file, and as [`Found::Bitmap`].
pub fn for_clipboard(picture: &RgbaImage) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let mut png = Vec::new();
    picture.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)?;
    // Bitmaps know nothing see-through: white is what most programs have
    // behind it.
    let mut solid = image::RgbImage::new(picture.width(), picture.height());
    for (to, from) in solid.pixels_mut().zip(picture.pixels()) {
        let [colors @ .., alpha] = from.0;
        let alpha = u32::from(alpha);
        to.0 = colors.map(|c| ((u32::from(c) * alpha + 255 * (255 - alpha)) / 255) as u8);
    }
    let mut bitmap = Vec::new();
    solid.write_with_encoder(BmpEncoder::new(&mut bitmap))?;
    // Without the header that only files have.
    Ok((png, bitmap.split_off(14)))
}

/// Of an animation, its first moment. Red first.
pub fn decode(content: &[u8]) -> anyhow::Result<RgbaImage> {
    Ok(open(Cursor::new(content), MEMORY_TO_SHOW)?.into_rgba8())
}

fn webp_moves(content: &[u8]) -> bool {
    WebPDecoder::new(Cursor::new(content)).is_ok_and(|d| d.has_animation())
}

type Moments = Box<dyn Iterator<Item = anyhow::Result<Frame>>>;

fn moments(content: Arc<[u8]>, format: ImageFormat) -> anyhow::Result<Moments> {
    let content = Cursor::new(content);
    let mut limits = Limits::default();
    limits.max_alloc = Some(MEMORY_TO_SHOW);
    let frames = match format {
        ImageFormat::Gif => {
            let mut decoder = GifDecoder::new(content)?;
            let (width, height) = decoder.dimensions();
            let pixels = u64::from(width) * u64::from(height);
            ensure!(pixels <= PICTURE_MAX_PIXELS, "too many pixels");
            decoder.set_limits(limits)?;
            decoder.into_frames()
        }
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(content)?;
            decoder.set_limits(limits)?;
            decoder.into_frames()
        }
        _ => bail!("not an animation"),
    };
    Ok(Box::new(frames.map(|f| Ok(f?))))
}

/// One picture of an animation, blue first.
#[derive(Clone)]
pub struct Moment {
    pub picture: RgbaImage,
    pub lasts: Duration,
}

/// Browsers take so short a time for a mistake and wait longer, and that's
/// what people know their GIFs by.
const TOO_SHORT: Duration = Duration::from_millis(10);

/// Small animations are unpacked once and then stay in memory, as long as all
/// of their pictures together take no more than this.
const KEPT: usize = 8 * 1024 * 1024;

/// Plays an animation again and again. Each picture of a large one is made
/// while the one before is shown, so there are never more than two in memory,
/// whatever the animation has. It ends when nobody takes them any more, or at once if there
/// is only one picture.
pub fn play(content: Arc<[u8]>, width: u32, height: u32) -> Receiver<Moment> {
    // Without room: the next one is made and then waits to be taken.
    let (give, take) = sync_channel(0);
    let run = move || {
        if let Err(err) = play_to(&give, &content, width, height) {
            log::info!("an animation ended early: {err:#}");
        }
    };
    let thread = std::thread::Builder::new().name("animation".into());
    if let Err(err) = thread.spawn(run) {
        log::warn!("no thread for an animation: {err}");
    }
    take
}

fn play_to(
    give: &SyncSender<Moment>,
    content: &Arc<[u8]>,
    width: u32,
    height: u32,
) -> anyhow::Result<()> {
    let format = image::guess_format(content)?;
    let mut kept = Some(Vec::new());
    let mut size = 0;
    loop {
        let mut shown = 0;
        for frame in moments(content.clone(), format)? {
            let frame = match frame {
                Ok(frame) => frame,
                // The rest is damaged: what's before that is worth seeing.
                Err(err) if shown > 0 => {
                    log::debug!("a damaged animation: {err:#}");
                    break;
                }
                Err(err) => return Err(err),
            };
            let lasts = Duration::from(frame.delay());
            let moment = Moment {
                picture: blue_first(shrunk(frame.into_buffer(), width, height)),
                lasts: if lasts <= TOO_SHORT {
                    Duration::from_millis(100)
                } else {
                    lasts
                },
            };
            size += moment.picture.len();
            if size > KEPT {
                kept = None;
            } else if let Some(kept) = &mut kept {
                kept.push(moment.clone());
            }
            if give.send(moment).is_err() {
                return Ok(());
            }
            shown += 1;
        }
        if shown < 2 {
            return Ok(());
        }
        if let Some(kept) = &kept {
            for moment in kept.iter().cycle() {
                if give.send(moment.clone()).is_err() {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Delay, Rgb, RgbImage, Rgba};

    fn file(picture: impl Into<DynamicImage>, format: ImageFormat) -> Vec<u8> {
        let mut file = Cursor::new(Vec::new());
        picture.into().write_to(&mut file, format).unwrap();
        file.into_inner()
    }

    /// Numbers that look random, the same each time.
    fn noise() -> impl FnMut() -> u8 {
        let mut seed = 1u32;
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        }
    }

    /// Soft shapes with a little noise, like a photo or a game.
    fn photo(width: u32, height: u32) -> RgbImage {
        let mut next = noise();
        RgbImage::from_fn(width, height, |x, y| {
            let wave = |by: f32, at: u32| ((at as f32 / by).sin() * 90. + 120.) as u8;
            let grain = next() % 12;
            Rgb([
                wave(97., x) + grain,
                wave(61., y) + grain,
                wave(143., x + y) + grain,
            ])
        })
    }

    /// Few colors and sharp edges, like a window with text.
    fn page(width: u32, height: u32) -> RgbImage {
        RgbImage::from_fn(width, height, |x, y| {
            let ink = y % 24 < 14 && x % 11 < 6 && (x / 11 + y / 24) % 5 != 0;
            Rgb(if ink { [20, 20, 30] } else { [245, 245, 250] })
        })
    }

    /// This many pictures, each `lasts` ms, in shades of red.
    pub fn gif(width: u32, height: u32, pictures: u32, lasts: u32) -> Vec<u8> {
        let mut file = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut file);
            encoder
                .set_repeat(image::codecs::gif::Repeat::Infinite)
                .unwrap();
            for n in 0..pictures {
                let shade = Rgba([(n * 40 + 40) as u8, 0, 0, 255]);
                let picture = RgbaImage::from_pixel(width, height, shade);
                let delay = Delay::from_numer_denom_ms(lasts, 1);
                let frame = Frame::from_parts(picture, 0, 0, delay);
                encoder.encode_frame(frame).unwrap();
            }
        }
        file
    }

    #[test]
    fn a_screenshot_stays_exact_and_a_photo_gets_small() {
        let text = page(1920, 1080);
        let sent = Prepared::new("a.b.bmp", file(text.clone(), ImageFormat::Bmp)).unwrap();
        assert_eq!(
            (sent.format, sent.name.as_str()),
            (PictureFormat::Png, "a.b.png")
        );
        assert_eq!(
            decode(&sent.content).unwrap(),
            DynamicImage::from(text).into_rgba8()
        );

        let game = file(photo(2560, 1440), ImageFormat::Png);
        let sent = Prepared::new("game.png", game.clone()).unwrap();
        assert_eq!(
            (sent.format, sent.name.as_str()),
            (PictureFormat::Jpeg, "game.jpg")
        );
        assert_eq!((sent.width, sent.height), (2560, 1440));
        println!(
            "a game's screen: {} KB instead of {}, for the chat {}",
            sent.content.len() / 1024,
            game.len() / 1024,
            sent.small.as_ref().unwrap().len() / 1024
        );
        assert!(sent.content.len() < game.len() / 2);
        let small = decode(sent.small.as_ref().unwrap()).unwrap();
        assert_eq!(small.dimensions(), (800, 450));
        assert!(sent.small.as_ref().unwrap().len() < 200 * 1024);
        assert_eq!(sent.preview.dimensions(), (440, 248));
    }

    #[test]
    fn small_pictures_need_no_smaller_copy() {
        let sent = Prepared::new("x.png", file(page(300, 200), ImageFormat::Png)).unwrap();
        assert!(sent.small.is_none());
        assert_eq!(sent.size(), sent.content.len());
    }

    #[test]
    fn large_photos_get_smaller() {
        // As a phone takes them: 12 megapixels.
        let start = std::time::Instant::now();
        let large = file(photo(4032, 3024), ImageFormat::Jpeg);
        println!("{} KB made in {:?}", large.len() / 1024, start.elapsed());
        let start = std::time::Instant::now();
        let sent = Prepared::new("IMG_1.jpeg", large).unwrap();
        println!("prepared in {:?}", start.elapsed());
        assert_eq!(sent.name, "IMG_1.jpg");
        assert!(sent.width * sent.height <= MOST_PIXELS);
        assert_eq!((sent.width, sent.height), (3325, 2494));
        // A long one stays as sharp as possible.
        let long = Prepared::new("chat.png", file(page(400, 17_000), ImageFormat::Png)).unwrap();
        assert_eq!(long.height, PICTURE_MAX_SIDE);
        assert_eq!(long.width, 386);
    }

    #[test]
    fn nothing_hidden_is_sent() {
        let mut photo = file(photo(300, 200), ImageFormat::Jpeg);
        let place = b"Exif\0\0 55.7558 N 37.6173 E";
        let mut note = vec![0xff, 0xe1];
        note.extend((place.len() as u16 + 2).to_be_bytes());
        note.extend(place);
        photo.splice(2..2, note);
        let hidden = |file: &[u8]| file.windows(7).any(|w| w == b"55.7558");
        assert!(hidden(&photo));
        let sent = Prepared::new("home.jpg", photo).unwrap();
        assert!(!hidden(&sent.content));
    }

    #[test]
    fn see_through_stays_see_through() {
        let picture = RgbaImage::from_fn(1000, 900, |x, _| {
            Rgba([200, 30, 30, if x < 500 { 0 } else { 255 }])
        });
        let sent = Prepared::new("x.webp", file(picture, ImageFormat::WebP)).unwrap();
        assert_eq!(sent.format, PictureFormat::Png);
        for content in [&sent.content, sent.small.as_ref().unwrap_or(&sent.content)] {
            let picture = decode(content).unwrap();
            assert_eq!(picture.get_pixel(5, 5).0[3], 0);
            assert_eq!(picture.get_pixel(picture.width() - 5, 5).0[3], 255);
        }
    }

    #[test]
    fn the_worst_picture_still_fits() {
        let mut next = noise();
        let noise = RgbImage::from_fn(3840, 2160, |_, _| Rgb([next(), next(), next()]));
        let sent = Prepared::new("noise.bmp", file(noise, ImageFormat::Bmp)).unwrap();
        println!("noise: {} KB", sent.content.len() / 1024);
        assert!(sent.content.len() <= PICTURE_MAX_BYTES);
        let small = sent.small.unwrap();
        assert!(small.len() <= SMALL_PICTURE_MAX_BYTES, "{}", small.len());
    }

    #[test]
    fn animations_go_as_they_are() {
        let whole = gif(200, 100, 3, 40);
        let sent = Prepared::new("cat", whole.clone()).unwrap();
        assert_eq!(&*sent.content, whole.as_slice());
        assert_eq!(
            (sent.format, sent.name.as_str()),
            (PictureFormat::Gif, "cat.gif")
        );
        assert!(sent.moves && sent.small.is_none());
        let mut large = whole;
        large.resize(PICTURE_MAX_BYTES + 1, 0);
        let problem = Prepared::new("cat.gif", large).err().unwrap().to_string();
        assert_eq!(
            problem,
            "cat.gif is too big: 11 MB. Animations can have at most 10 MB"
        );
    }

    #[test]
    fn an_animation_plays_again_and_again() {
        let red = |m: &Moment| m.picture.get_pixel(3, 3).0[2];
        let moments = play(gif(200, 100, 3, 40).into(), 100, 100);
        let first: Vec<_> = moments.iter().take(7).collect();
        let shades: Vec<_> = first.iter().map(red).collect();
        for (got, shade) in shades.iter().zip([40u8, 80, 120, 40, 80, 120, 40]) {
            assert!(got.abs_diff(shade) < 8, "{shades:?}");
        }
        for moment in &first {
            assert_eq!(moment.picture.dimensions(), (100, 50));
            assert_eq!(moment.lasts, Duration::from_millis(40));
        }
        // One that's too large to keep.
        let (width, height) = (1000, 800);
        assert!((width * height * 4 * 3) as usize > KEPT);
        let moments = play(gif(width, height, 3, 40).into(), width, height);
        let again: Vec<_> = moments.iter().take(7).map(|m| red(&m)).collect();
        assert_eq!(again, shades);
        // Too short to be meant.
        let moments = play(gif(20, 10, 2, 0).into(), 100, 100);
        assert_eq!(moments.recv().unwrap().lasts, Duration::from_millis(100));
        // Nothing to play.
        assert_eq!(play(gif(20, 10, 1, 40).into(), 100, 100).iter().count(), 1);
    }

    #[test]
    fn damaged_animations_show_what_they_have() {
        let mut half = gif(200, 100, 6, 40);
        half.truncate(half.len() * 2 / 3);
        let shown = play(half.into(), 200, 100).iter().take(20).count();
        assert_eq!(shown, 20, "the good part should go on");
        assert_eq!(play(b"GIF89a".to_vec().into(), 9, 9).iter().count(), 0);
        assert!(Prepared::new("x.gif", b"GIF89a and then".to_vec()).is_err());
    }

    #[test]
    fn other_files_are_refused_in_plain_words() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("list.txt");
        std::fs::write(&path, "shopping list").unwrap();
        let problem = |path: &Path| Prepared::from_file(path).err().unwrap().to_string();
        let expected = "Nerve can't show list.txt. PNG, JPEG, WebP, GIF and BMP pictures work";
        assert_eq!(problem(&path), expected);
        assert_eq!(
            problem(&folder.path().join("x.png")),
            "x.png can't be opened"
        );
        assert!(Prepared::from_file(folder.path()).is_err());
        assert!(unpack(b"\x89PNG\r\n\x1a\n and then nothing", 9, 9).is_err());
    }

    #[test]
    fn pictures_for_other_programs() {
        let mut picture = RgbaImage::from_pixel(5, 3, Rgba([200, 10, 20, 255]));
        picture.put_pixel(0, 0, Rgba([0, 0, 0, 0]));
        let (png, bitmap) = for_clipboard(&picture).unwrap();
        assert_eq!(decode(&png).unwrap(), picture);
        let back = Prepared::from_clipboard(Found::Bitmap(bitmap)).unwrap();
        assert_eq!(back.preview.dimensions(), (5, 3));
        assert_eq!(back.preview.get_pixel(0, 0).0, [255; 4]);
        assert_eq!(back.preview.get_pixel(4, 2).0, [200, 10, 20, 255]);
        assert_eq!(back.name, "picture.png");
    }

    #[test]
    fn sizes_fit() {
        assert_eq!(fit(1920, 1080, 440, 330), (440, 248));
        assert_eq!(fit(1000, 2000, 440, 330), (165, 330));
        assert_eq!(fit(30, 20, 440, 330), (30, 20));
        assert_eq!(fit(10_000, 1, 440, 330), (440, 1));
    }
}
