//! The pictures built into the app: icons, the characters people get as
//! their avatars, and the landscape behind voice channels.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use gpui::prelude::FluentBuilder;
use gpui::{
    App, AssetSource, Bounds, ContentMask, Corners, Div, Hsla, Image, ImageFormat, IntoElement,
    ParentElement, RenderImage, SharedString, Styled, canvas, div, point, px, rgb, size,
};
use gpui_component::{Icon, Sizable};
use image::RgbaImage;
use image::imageops::{self, FilterType};

/// `("elf", "<svg…")` for every named file in a folder of `assets`.
macro_rules! drawings {
    ($folder:literal: $($name:literal),* $(,)?) => {
        [$((
            $name,
            include_str!(concat!("../../assets/", $folder, "/", $name, ".svg")),
        )),*]
    };
}

/// One color each; takes the color of the text around it. gpui-component's
/// own widgets look some of these up by name too.
const ICONS: &[(&str, &str)] = &drawings!("icons":
    "audio-settings", "bell", "bell-off", "channels", "circle-check", "circle-x", "close", "full-screen", "hash",
    "headphones", "headphones-off", "invite", "leave", "loader", "maximize", "microphone",
    "microphone-off", "minimize", "people", "plus", "restore", "send", "share-screen", "sign-out",
    "voice", "window",
);

/// The heroes and monsters of a game that doesn't exist: those of real ones
/// belong to somebody.
const CHARACTERS: [(&str, &str); 16] = drawings!("characters":
    "knight", "wizard", "elf", "dragon", "pirate", "robot", "ninja", "witch",
    "viking", "slime", "astronaut", "vampire", "goblin", "ghost", "skeleton", "mimic",
);

/// Backgrounds for the characters.
const COLORS: [u32; 8] = [
    0xf6cf86, 0x8fd6c6, 0xf0a6b4, 0x9dbdea, 0xb7d79a, 0xcbb8ee, 0xf2c1a0, 0xa9d9c0,
];

/// Characters that would get lost on one of the backgrounds.
const LOST_ON: [(&str, usize); 6] = [
    ("dragon", 2),
    ("slime", 4),
    ("goblin", 4),
    ("ghost", 5),
    ("witch", 6),
    ("viking", 6),
];

const FONTS: [&[u8]; 4] = [
    include_bytes!("../../assets/fonts/Nunito-Medium.ttf"),
    include_bytes!("../../assets/fonts/Nunito-SemiBold.ttf"),
    include_bytes!("../../assets/fonts/Nunito-Bold.ttf"),
    include_bytes!("../../assets/fonts/Nunito-ExtraBold.ttf"),
];
pub const FONT: &str = "Nunito";

/// Hands the icons to GPUI.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        let name = path
            .strip_prefix("icons/")
            .and_then(|p| p.strip_suffix(".svg"));
        let icon = ICONS.iter().find(|(icon, _)| Some(*icon) == name);
        Ok(icon.map(|(_, svg)| Cow::Borrowed(svg.as_bytes())))
    }

    fn list(&self, _path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

pub fn load_fonts(cx: &App) {
    let fonts = FONTS.iter().map(|font| Cow::Borrowed(*font)).collect();
    if let Err(err) = cx.text_system().add_fonts(fonts) {
        log::warn!("couldn't load the app's font: {err:#}");
    }
}

pub fn icon(name: &'static str, size: f32) -> Icon {
    debug_assert!(
        ICONS.iter().any(|(icon, _)| *icon == name),
        "no icon {name}"
    );
    Icon::empty()
        .path(format!("icons/{name}.svg"))
        .with_size(px(size))
}

/// Whoever has this id always gets the same character, on the same background.
/// Ids count up, so the first 112 people all look different.
fn look(user: i64) -> (usize, usize) {
    let id = user.rem_euclid((CHARACTERS.len() * COLORS.len()) as i64) as usize;
    let character = id % CHARACTERS.len();
    let lost_on = LOST_ON
        .iter()
        .find(|(name, _)| *name == CHARACTERS[character].0)
        .map(|(_, color)| *color);
    let colors: Vec<_> = (0..COLORS.len()).filter(|c| Some(*c) != lost_on).collect();
    let color = colors[(character + id / CHARACTERS.len() * 3) % colors.len()];
    (character, color)
}

/// Pictures drawn at the size they're shown in, kept for the next frame.
#[derive(Default)]
struct Drawn {
    /// By character and width in screen pixels.
    characters: HashMap<(usize, u32), Arc<RenderImage>>,
    /// By person.
    photos: HashMap<i64, Photo>,
    /// Not shown any more, but still on the graphics card.
    outdated: Vec<Arc<RenderImage>>,
    /// The last one of each, with its width in screen pixels.
    landscapes: HashMap<Landscape, (u32, Arc<RenderImage>)>,
}

/// The picture someone chose instead of their character.
struct Photo {
    name: String,
    picture: RgbaImage,
    /// Without see-through parts.
    solid: bool,
    /// By width in screen pixels.
    drawn: HashMap<u32, Arc<RenderImage>>,
}

impl Photo {
    /// The graphics card alone would make a small copy look ragged.
    fn draw(&mut self, width: u32) -> Arc<RenderImage> {
        let picture = &self.picture;
        let drawn = self.drawn.entry(width).or_insert_with(|| {
            let mut small = imageops::resize(picture, width, width, FilterType::Lanczos3);
            for pixel in small.pixels_mut() {
                pixel.0.swap(0, 2); // GPUI wants blue first
            }
            Arc::new(RenderImage::new(vec![image::Frame::new(small)]))
        });
        drawn.clone()
    }
}

thread_local! {
    static DRAWN: RefCell<Drawn> = RefCell::default();
}

/// Which picture of someone is shown instead of their character, if any.
pub fn photo_name(user: i64) -> Option<String> {
    DRAWN.with_borrow(|drawn| drawn.photos.get(&user).map(|p| p.name.clone()))
}

pub fn set_photo(user: i64, name: String, picture: RgbaImage) {
    forget_photo(user);
    let photo = Photo {
        name,
        solid: picture.pixels().all(|p| p.0[3] == 255),
        picture,
        drawn: HashMap::new(),
    };
    DRAWN.with_borrow_mut(|drawn| drawn.photos.insert(user, photo));
}

pub fn forget_photo(user: i64) {
    DRAWN.with_borrow_mut(|drawn| {
        if let Some(photo) = drawn.photos.remove(&user) {
            drawn.outdated.extend(photo.drawn.into_values());
        }
    });
}

/// On another server, the same ids are other people.
pub fn forget_photos() {
    let users: Vec<_> = DRAWN.with_borrow(|drawn| drawn.photos.keys().copied().collect());
    users.into_iter().for_each(forget_photo);
}

fn draw(svg: &str, width: u32, height: u32, cx: &App) -> Option<Arc<RenderImage>> {
    // GPUI draws a picture in the size that the picture itself asks for.
    let sized = format!("<svg width=\"{width}\" height=\"{height}\" ");
    let svg = svg.replacen("<svg ", &sized, 1);
    let image = Image::from_bytes(ImageFormat::Svg, svg.into_bytes())
        .to_image_data(cx.svg_renderer())
        .inspect_err(|err| log::warn!("couldn't draw a picture: {err:#}"))
        .ok()?;
    // It comes back as red, green, blue, already multiplied with the
    // transparency. What GPUI shows is blue, green, red, and isn't.
    let mut pixels = image.as_bytes(0)?.to_vec();
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
        let alpha = u32::from(pixel[3]);
        for part in &mut pixel[..3] {
            let full = (u32::from(*part) * 255).checked_div(alpha);
            *part = full.unwrap_or(0).min(255) as u8;
        }
    }
    let size = image.size(0);
    let (width, height) = (size.width.0 as u32, size.height.0 as u32);
    let image = RgbaImage::from_raw(width, height, pixels)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(image)])))
}

/// Someone's picture in a circle: the one they chose, or their character.
pub fn avatar(user: i64, diameter: f32) -> Div {
    avatar_in_motion(user, diameter, diameter)
}

/// An avatar that changes its size: drawn once, for `largest`.
pub fn avatar_in_motion(user: i64, diameter: f32, largest: f32) -> Div {
    let (character, color) = look(user);
    // Its color would shine through at the edge.
    let covered = DRAWN.with_borrow(|drawn| drawn.photos.get(&user).is_some_and(|p| p.solid));
    let picture = canvas(
        |_, _, _| (),
        move |bounds, _, window, cx| {
            let width = (largest * window.scale_factor()).ceil() as u32;
            let image = DRAWN.with_borrow_mut(|drawn| {
                for old in drawn.outdated.drain(..) {
                    let _ = window.drop_image(old);
                }
                if let Some(photo) = drawn.photos.get_mut(&user) {
                    return Some(photo.draw(width));
                }
                let known = drawn.characters.get(&(character, width)).cloned();
                known.or_else(|| {
                    let image = draw(CHARACTERS[character].1, width, width, cx)?;
                    drawn.characters.insert((character, width), image.clone());
                    Some(image)
                })
            });
            if let Some(image) = image {
                let round = Corners::all(bounds.size.width / 2.);
                let _ = window.paint_image(bounds, round, image, 0, false);
            }
        },
    );
    div()
        .flex_none()
        .size(px(diameter))
        .rounded_full()
        .when(!covered, |d| d.bg(rgb(COLORS[color])))
        .child(picture.size_full())
}

/// The twilight landscape, in two shapes. It's the same one for every
/// channel: a channel can have any name, so none gets a scene of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Landscape {
    /// Over a text channel.
    Wide,
    /// Behind a whole window.
    Tall,
}

impl Landscape {
    fn drawing(self) -> (&'static str, f32, f32) {
        match self {
            Self::Wide => (include_str!("../../assets/landscape-wide.svg"), 1200., 400.),
            Self::Tall => (include_str!("../../assets/landscape-tall.svg"), 1200., 750.),
        }
    }
}

/// Fills the element around it; the ground stays at the bottom, the sky is
/// cut off as needed.
pub fn landscape(which: Landscape) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, cx| {
            let (svg, width, height) = which.drawing();
            let scale = (bounds.size.width / px(width)).max(bounds.size.height / px(height));
            let whole = size(px(width * scale), px(height * scale));
            let left = bounds.center().x - whole.width / 2.;
            let place = Bounds::new(point(left, bounds.bottom() - whole.height), whole);
            // Resizing the window redraws it only now and then.
            let sharp = f32::from(whole.width) * window.scale_factor();
            let pixels = ((sharp / 400.).ceil() * 400.).clamp(800., 3200.) as u32;
            let image = DRAWN.with_borrow_mut(|drawn| {
                if let Some((width, image)) = drawn.landscapes.get(&which)
                    && *width == pixels
                {
                    return Some(image.clone());
                }
                let rows = (pixels as f32 * height / width) as u32;
                let image = draw(svg, pixels, rows, cx)?;
                let old = drawn.landscapes.insert(which, (pixels, image.clone()));
                if let Some((_, old)) = old {
                    let _ = window.drop_image(old);
                }
                Some(image)
            });
            if let Some(image) = image {
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    let _ = window.paint_image(place, Corners::default(), image, 0, false);
                });
            }
        },
    )
    .absolute()
    .size_full()
}

/// A soft edge: `color` at the bottom (or top), clear at the other end.
pub fn fade(color: Hsla, height: f32, at_the_top: bool) -> Div {
    let from = gpui::linear_color_stop(color, 0.);
    let to = gpui::linear_color_stop(color.opacity(0.), 1.);
    let angle = if at_the_top { 180. } else { 0. };
    let edge = div()
        .absolute()
        .left_0()
        .right_0()
        .h(px(height))
        .bg(gpui::linear_gradient(angle, from, to));
    if at_the_top {
        edge.top_0()
    } else {
        edge.bottom_0()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use std::collections::HashSet;

    #[test]
    fn friends_look_different() {
        // Everyone on a server for 30 friends, and then some.
        let looks: HashSet<_> = (1..=100).map(look).collect();
        assert_eq!(looks.len(), 100);
        let characters: HashSet<_> = (1..=16).map(|id| look(id).0).collect();
        assert_eq!(characters.len(), 16, "the first 16 are all different");
        assert_eq!(look(5), look(5));
        look(-1); // no panic
    }

    #[test]
    fn a_chosen_picture_takes_the_characters_place() {
        let orange = RgbaImage::from_pixel(256, 256, image::Rgba([250, 140, 20, 255]));
        assert_eq!(photo_name(7), None);
        set_photo(7, "first".into(), orange);
        assert_eq!(photo_name(7).as_deref(), Some("first"));
        let draw = |user, width| {
            DRAWN.with_borrow_mut(|drawn| drawn.photos.get_mut(&user).unwrap().draw(width))
        };
        let small = draw(7, 38);
        assert_eq!(small.size(0).width.0, 38);
        assert_eq!(small.as_bytes(0).unwrap()[..4], [20, 140, 250, 255]);
        assert!(Arc::ptr_eq(&small, &draw(7, 38)), "drawn again");

        // The old one leaves the graphics card, too.
        let clear = RgbaImage::from_pixel(256, 256, image::Rgba([0; 4]));
        set_photo(7, "second".into(), clear);
        assert_eq!(DRAWN.with_borrow(|d| d.outdated.len()), 1);
        assert!(!DRAWN.with_borrow(|d| d.photos[&7].solid));
        forget_photos();
        assert_eq!(photo_name(7), None);
    }

    #[gpui::test]
    fn everything_can_be_drawn(cx: &mut TestAppContext) {
        cx.update(|cx| {
            for (name, svg) in CHARACTERS {
                let image = draw(svg, 80, 80, cx).expect(name);
                let pixels = image.as_bytes(0).unwrap();
                assert_eq!(pixels.len(), 80 * 80 * 4, "{name}");
                // The middle of the face is there, the corner is empty.
                assert_eq!(pixels[(40 * 80 + 40) * 4 + 3], 255, "{name}");
                assert_eq!(pixels[3], 0, "{name}");
            }
            for which in [Landscape::Wide, Landscape::Tall] {
                let (svg, width, height) = which.drawing();
                let image = draw(svg, width as u32, height as u32, cx).unwrap();
                let pixels = image.as_bytes(0).unwrap();
                assert!(pixels.chunks_exact(4).all(|p| p[3] == 255), "{which:?}");
                // The sky is dark blue: more blue than red.
                assert!(pixels[0] > pixels[2], "{which:?}: red and blue swapped");
            }
            for (name, svg) in ICONS {
                let icon = Image::from_bytes(ImageFormat::Svg, svg.as_bytes().to_vec());
                let drawn = icon.to_image_data(cx.svg_renderer());
                assert!(drawn.is_ok(), "{name}");
            }
        });
    }
}
