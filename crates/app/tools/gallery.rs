//! Fills the first text channel with made-up pictures and GIFs, through the
//! same code as the app, and says how long that takes. For looking at a full
//! channel, and for measuring what it costs (`.github/check-pictures.ps1`).
//!
//! ```sh
//! cargo run --release -p nerve-app --features gallery --bin gallery -- \
//!     http://127.0.0.1:7878 bob password1 50 10
//! ```

use std::io::Cursor;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context;
use image::codecs::gif::{GifEncoder, Repeat};
use image::{Delay, DynamicImage, Frame, ImageFormat, Rgba, RgbaImage};
use nerve_app::client::{Api, Gateway, GatewayUpdate};
use nerve_app::outgoing::{Delivered, Outgoing};
use nerve_app::pictures::Prepared;
use nerve_proto::{ChannelId, ChannelKind, PICTURES_PER_MESSAGE, ServerEvent};

/// Hills in front of a sky, with grain as in a photo. `n` changes the colors,
/// `at` (from 0 to 1) moves the sun.
fn landscape(width: u32, height: u32, n: u32, at: f32, grain: u32) -> RgbaImage {
    let mut seed = n.wrapping_mul(7919) + 1;
    let (w, h) = (width as f32, height as f32);
    let hue = [n * 53 % 90, n * 31 % 80, n * 17 % 100].map(|c| c as f32);
    let sun = (w * (0.1 + 0.8 * at), h * 0.3, h * 0.12);
    RgbaImage::from_fn(width, height, |x, y| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let (x, y) = (x as f32, y as f32);
        let hill = h * (0.62 + 0.12 * (x / w * 7. + n as f32).sin() + 0.03 * (x / w * 41.).sin());
        let color = if y > hill {
            let deep = (y - hill) / h;
            [
                20. + hue[0] * 0.4,
                90. - 120. * deep + hue[1] * 0.4,
                50. + hue[2] * 0.3,
            ]
        } else if (x - sun.0).hypot(y - sun.1) < sun.2 {
            [250., 225., 160.]
        } else {
            let low = y / h;
            [
                60. + hue[0] + 120. * low,
                80. + hue[1] + 60. * low,
                150. + hue[2],
            ]
        };
        let noise = (seed % (2 * grain + 1)) as f32 - grain as f32;
        let [r, g, b] = color.map(|c| (c + noise).clamp(0., 255.) as u8);
        Rgba([r, g, b, 255])
    })
}

fn photo(width: u32, height: u32, n: u32) -> anyhow::Result<Vec<u8>> {
    let picture = DynamicImage::from(landscape(width, height, n, 0.7, 14)).into_rgb8();
    let mut file = Vec::new();
    picture.write_to(&mut Cursor::new(&mut file), ImageFormat::Jpeg)?;
    Ok(file)
}

/// 1.5 s, again and again, with 20 pictures a second.
fn gif(n: u32) -> anyhow::Result<Vec<u8>> {
    const PICTURES: u32 = 30;
    let mut file = Vec::new();
    let mut encoder = GifEncoder::new_with_speed(&mut file, 30);
    encoder.set_repeat(Repeat::Infinite)?;
    for at in 0..PICTURES {
        let picture = landscape(480, 270, n, at as f32 / PICTURES as f32, 2);
        let delay = Delay::from_numer_denom_ms(50, 1);
        encoder.encode_frame(Frame::from_parts(picture, 0, 0, delay))?;
    }
    drop(encoder);
    Ok(file)
}

async fn send(api: &Api, to: ChannelId, text: &str, files: Vec<Prepared>) -> anyhow::Result<f64> {
    let files = files.into_iter().map(Arc::new).collect();
    let message = Outgoing::new(to, text.into(), files);
    let start = Instant::now();
    let sent = message.deliver(api).await?;
    anyhow::ensure!(matches!(sent, Delivered::Now(_)), "sent twice");
    Ok(start.elapsed().as_secs_f64() * 1000.)
}

fn megabytes(files: &[Prepared]) -> f64 {
    files.iter().map(Prepared::size).sum::<usize>() as f64 / 1e6
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, server, username, password, pictures, gifs] = args.as_slice() else {
        anyhow::bail!("usage: gallery <server> <username> <password> <pictures> <gifs>");
    };
    let (pictures, gifs): (u32, u32) = (pictures.parse()?, gifs.parse()?);
    let auth = Api::new(server)?.login(username, password).await?;
    let api = Api::new(server)?.with_token(auth.token.clone());
    let runtime = tokio::runtime::Handle::current();
    let (_gateway, mut updates) = Gateway::spawn(&runtime, api.gateway_url(), auth.token);
    let channel = loop {
        match updates.recv().await {
            Some(GatewayUpdate::Event(event)) => {
                if let ServerEvent::Ready { channels, .. } = *event {
                    let text = channels.iter().find(|c| c.kind == ChannelKind::Text);
                    break text.context("no text channel")?.id;
                }
            }
            Some(GatewayUpdate::Unauthorized) | None => anyhow::bail!("couldn't connect"),
            Some(_) => {}
        }
    };

    // What a phone's camera makes.
    let file = photo(4032, 3024, 1000)?;
    let size = file.len() as f64 / 1e6;
    let start = Instant::now();
    let large = vec![Prepared::new("from a phone.jpg", file)?];
    println!(
        "a photo with 12 megapixels and {size:.1} MB is ready after {} ms: {}x{}, {:.1} MB",
        start.elapsed().as_millis(),
        large[0].width,
        large[0].height,
        megabytes(&large),
    );
    let took = send(&api, channel, "from my phone", large).await?;
    println!("sent in {took:.0} ms");

    let mut numbers = 0..pictures;
    loop {
        let some = numbers.by_ref().take(PICTURES_PER_MESSAGE / 2);
        let files = some.map(|n| Prepared::new(&format!("{n}.jpg"), photo(1920, 1080, n)?));
        let files = files.collect::<anyhow::Result<Vec<_>>>()?;
        if files.is_empty() {
            break;
        }
        let about = format!("{} pictures, {:.1} MB", files.len(), megabytes(&files));
        let took = send(&api, channel, &about, files).await?;
        println!("{about}: sent in {took:.0} ms");
    }
    let mut numbers = 0..gifs;
    loop {
        let some = numbers.by_ref().take(PICTURES_PER_MESSAGE);
        let files = some.map(|n| Prepared::new(&format!("{n}.gif"), gif(n)?));
        let files = files.collect::<anyhow::Result<Vec<_>>>()?;
        if files.is_empty() {
            break;
        }
        let about = format!("{} GIFs, {:.1} MB", files.len(), megabytes(&files));
        let took = send(&api, channel, &about, files).await?;
        println!("{about}: sent in {took:.0} ms");
    }
    Ok(())
}
