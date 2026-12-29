//! Pictures from other programs and for them, through the clipboard. GPUI can
//! do that, too, but on Windows only the "PNG" kind: Print Screen and older
//! programs don't offer that, and of several copied files it makes one name.

use std::path::PathBuf;

/// What's there to paste besides text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Files(Vec<PathBuf>),
    /// A whole file, such as PNG.
    Picture(Vec<u8>),
    /// A BMP file without its first 14 bytes, which is how Windows keeps
    /// pictures.
    Bitmap(Vec<u8>),
}

/// Nothing if there's text: tables and web pages come as both, and whoever
/// pastes into a message wants the text.
#[cfg(windows)]
pub fn read() -> Option<Found> {
    use clipboard_win::formats::{CF_DIB, CF_HDROP, CF_UNICODETEXT};
    use clipboard_win::{Clipboard, raw};

    let _open = Clipboard::new_attempts(10)
        .inspect_err(|err| log::warn!("can't open the clipboard: {err}"))
        .ok()?;
    if raw::is_format_avail(CF_HDROP) {
        let mut files = Vec::new();
        raw::get_file_list_path(&mut files).ok()?;
        return Some(Found::Files(files));
    }
    if raw::is_format_avail(CF_UNICODETEXT) {
        return None;
    }
    let read = |kind| {
        let mut content = Vec::new();
        raw::get_vec(kind, &mut content).ok()?;
        (!content.is_empty()).then_some(content)
    };
    for name in ["GIF", "PNG", "JFIF"] {
        if let Some(kind) = raw::register_format(name)
            && raw::is_format_avail(kind.get())
            && let Some(content) = read(kind.get())
        {
            return Some(Found::Picture(content));
        }
    }
    // Windows makes this out of any other kind of bitmap by itself.
    raw::is_format_avail(CF_DIB)
        .then(|| read(CF_DIB))
        .flatten()
        .map(Found::Bitmap)
}

/// `png` for programs that know it, `bitmap` (see [`Found::Bitmap`]) for all
/// others.
#[cfg(windows)]
pub fn write(png: &[u8], bitmap: &[u8]) -> anyhow::Result<()> {
    use clipboard_win::formats::CF_DIB;
    use clipboard_win::{Clipboard, raw};

    let failed = |err| anyhow::anyhow!("Windows didn't take the picture: {err}");
    let _open = Clipboard::new_attempts(10).map_err(failed)?;
    raw::empty().map_err(failed)?;
    if let Some(kind) = raw::register_format("PNG") {
        raw::set_without_clear(kind.get(), png).map_err(failed)?;
    }
    raw::set_without_clear(CF_DIB, bitmap).map_err(failed)
}

/// It changes what whoever uses this computer has copied, so it only runs
/// where nobody does (`--ignored`, on GitHub).
#[cfg(all(test, windows))]
#[test]
#[ignore = "replaces what's on the clipboard"]
fn pictures_go_to_other_programs_and_back() {
    use crate::pictures::{self, Prepared};
    use clipboard_win::{Clipboard, formats, raw};

    let red = image::RgbaImage::from_pixel(30, 20, image::Rgba([200, 10, 20, 255]));
    let (png, bitmap) = pictures::for_clipboard(&red).unwrap();
    write(&png, &bitmap).unwrap();
    assert_eq!(read(), Some(Found::Picture(png)));

    // As Print Screen does it: only a bitmap.
    {
        let _open = Clipboard::new_attempts(10).unwrap();
        raw::set(formats::CF_DIB, &bitmap).unwrap();
    }
    let found = read().unwrap();
    assert!(matches!(found, Found::Bitmap(_)), "{found:?}");
    let picture = Prepared::from_clipboard(found).unwrap();
    assert_eq!((picture.width, picture.height), (30, 20));
    assert_eq!(picture.preview.get_pixel(3, 3).0, [200, 10, 20, 255]);

    // Files, more than one.
    {
        let _open = Clipboard::new_attempts(10).unwrap();
        raw::set_file_list(&["C:\\a b.png", "C:\\ü.gif"]).unwrap();
    }
    let files = ["C:\\a b.png", "C:\\ü.gif"].map(PathBuf::from).to_vec();
    assert_eq!(read(), Some(Found::Files(files)));

    // Text stays text.
    clipboard_win::set_clipboard_string("hello").unwrap();
    assert_eq!(read(), None);
}
