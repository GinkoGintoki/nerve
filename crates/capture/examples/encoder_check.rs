//! Checks this computer's H.264 encoders with pictures like a game's: how
//! many per second, how late, how many bits, and whether they obey. Windows
//! only; a double click is enough. The results also go to
//! `nerve-encoder-check.txt` next to the program.
//!
//! ```sh
//! encoder_check                 # graphics cards
//! encoder_check processor       # Windows' own encoder, as CI does
//! encoder_check processor DIR   # ...and keep what came out, to look at
//! ```

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nerve_capture::encoder::{self, Encoded, Encoder, Event, Format, Kind};

/// As in `nerve_voice::stream::Quality`.
const FORMATS: [(&str, Format); 4] = [
    ("720p30", format(1280, 720, 30, 2_500_000)),
    ("1080p60", format(1920, 1080, 60, 6_000_000)),
    ("1440p30", format(2560, 1440, 30, 7_000_000)),
    ("1440p60", format(2560, 1440, 60, 10_000_000)),
];

const fn format(width: u32, height: u32, fps: u32, bitrate: u32) -> Format {
    Format {
        width,
        height,
        fps,
        bitrate,
    }
}

/// Each format runs this long, at half the bitrate from the middle on.
const SECONDS: u32 = 6;

/// Prints, and remembers for the file.
#[derive(Default)]
struct Report(String);

impl Report {
    fn line(&mut self, line: impl AsRef<str>) {
        println!("{}", line.as_ref());
        self.0 += line.as_ref();
        self.0 += "\r\n";
    }
}

fn main() {
    env_logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let kind = match args.first().map(String::as_str) {
        Some("processor") => Kind::Processor,
        _ => Kind::GraphicsCard,
    };
    let keep = args.get(1).map(PathBuf::from);
    let mut report = Report::default();
    report.line(format!("Nerve encoder check, {kind:?}"));
    let good = check_all(kind, keep, &mut report);
    if !args.is_empty() {
        std::process::exit(!good as i32);
    }
    // Started with a double click: leave something behind, and the window
    // open.
    let file = std::env::current_exe()
        .unwrap_or_default()
        .with_file_name("nerve-encoder-check.txt");
    match std::fs::write(&file, &report.0) {
        Ok(()) => println!("\nAlso saved as {}", file.display()),
        Err(err) => println!("\nCouldn't save the results: {err}"),
    }
    print!("Press Enter to close. ");
    let _ = std::io::stdout().flush();
    let _ = std::io::stdin().read_line(&mut String::new());
}

fn check_all(kind: Kind, keep: Option<PathBuf>, report: &mut Report) -> bool {
    let names = match encoder::names(kind) {
        Ok(names) => names,
        Err(err) => {
            report.line(format!("Can't ask Windows for encoders: {err:#}"));
            return false;
        }
    };
    if names.is_empty() {
        report.line("This computer has no such encoder.");
        return false;
    }
    let mut good = true;
    for name in &names {
        report.line(format!("\r\n{name}"));
        for (quality, format) in FORMATS {
            match check(kind, name, format) {
                Ok((result, ok, pictures)) => {
                    report.line(format!("  {quality}: {result}"));
                    good &= ok;
                    if let Some(folder) = &keep {
                        let file = folder.join(format!("{quality}.h264"));
                        let data: Vec<u8> = pictures.into_iter().flat_map(|p| p.data).collect();
                        std::fs::write(file, data).expect("keeping the pictures");
                    }
                }
                Err(err) => {
                    report.line(format!("  {quality}: FAILED: {err:#}"));
                    good = false;
                }
            }
        }
    }
    report.line(match encoder::find(kind, FORMATS[1].1) {
        Ok(name) => format!("\r\nNerve would use: {name}"),
        Err(err) => format!("\r\nNerve would use none: {err:#}"),
    });
    good
}

/// What came out, and how long after it went in.
type Log = Arc<Mutex<(Vec<(Encoded, Duration)>, Option<String>)>>;

fn check(kind: Kind, name: &str, format: Format) -> anyhow::Result<(String, bool, Vec<Encoded>)> {
    let film = Arc::new(Film::new(format));
    let log = Log::default();
    let writer = log.clone();
    let opening = Instant::now();
    let start: Arc<Mutex<Option<Instant>>> = Arc::default();
    let started = start.clone();
    let encoder = Encoder::open(
        kind,
        name,
        format,
        Box::new(move |event| {
            let mut log = writer.lock().unwrap();
            match event {
                Event::Picture(picture) => {
                    let went_in = Duration::from_micros(picture.time_us as u64);
                    let now = started.lock().unwrap().map_or(went_in, |s| s.elapsed());
                    log.0.push((picture, now.saturating_sub(went_in)));
                }
                Event::Failed(why) => log.1 = Some(why),
            }
        }),
    )?;
    let opening = opening.elapsed();

    let begin = Instant::now();
    *start.lock().unwrap() = Some(begin);
    let frame = Duration::from_secs(1) / format.fps;
    let count = SECONDS * format.fps;
    // Ask for a full picture in the middle of the first half.
    let asked = count / 4;
    for n in 0..count {
        if n == count / 2 {
            encoder.set_bitrate(format.bitrate / 2);
        }
        let film = film.clone();
        let time = begin.elapsed().as_micros() as i64;
        encoder.encode(Box::new(move |out| film.draw(n, out)), time, n == asked);
        std::thread::sleep((begin + frame * (n + 1)).saturating_duration_since(Instant::now()));
    }
    std::thread::sleep(Duration::from_millis(500));
    drop(encoder);
    let mut log = log.lock().unwrap();
    if let Some(why) = log.1.take() {
        anyhow::bail!("{why} (after {} pictures)", log.0.len());
    }
    let (pictures, mut late): (Vec<_>, Vec<_>) = std::mem::take(&mut log.0).into_iter().unzip();
    anyhow::ensure!(!pictures.is_empty(), "nothing came out");
    anyhow::ensure!(pictures[0].full, "starts in the middle");
    late.sort();

    let fps = pictures.len() as f64 / SECONDS as f64;
    let asked_at = (frame * asked).as_micros() as i64;
    let full: Vec<_> = pictures.iter().filter(|p| p.full).collect();
    let obeyed = full
        .iter()
        .any(|p| (asked_at - 50_000..asked_at + 200_000).contains(&p.time_us));
    // The busiest second of each half, once the encoder had one to adjust.
    let busiest = |half: u32| {
        let from = (half * SECONDS / 2 + 1) as i64 * 10;
        let until = ((half + 1) * SECONDS / 2) as i64 * 10 - 10;
        let second = |from: i64| {
            let part = from * 100_000..from * 100_000 + 1_000_000;
            let inside = pictures.iter().filter(|p| part.contains(&p.time_us));
            inside.map(|p| p.data.len() * 8).sum::<usize>()
        };
        (from..=until).map(second).max().unwrap_or(0) as f64 / 1e6
    };
    let (before, after) = (busiest(0), busiest(1));
    let asked_rate = format.bitrate as f64 / 1e6;
    let ms = |part: f64| late[((late.len() - 1) as f64 * part) as usize].as_secs_f64() * 1e3;
    // Easy pictures may need less than they're allowed.
    let modest = before < asked_rate * 1.25 && after < asked_rate / 2.0 * 1.25;
    // CI's small machine can't keep up with everything without a graphics
    // card.
    let hard = kind == Kind::Processor && format.height * format.fps > 1080 * 60;
    let enough = format.fps as f64 * if hard { 0.5 } else { 0.95 };
    let ok = fps >= enough && obeyed && (modest || hard);
    let result = format!(
        "{fps:.1} of {} fps, {:.0} ms late (95%: {:.0}, worst {:.0}), {before:.1} then {after:.1} Mbit/s \
         (asked: {asked_rate:.1}, {:.1}), {} full pictures, {}, opened in {} ms{}",
        format.fps,
        ms(0.5),
        ms(0.95),
        ms(1.0),
        asked_rate / 2.0,
        full.len(),
        if obeyed {
            "one on demand"
        } else {
            "NOT on demand"
        },
        opening.as_millis(),
        if ok { "" } else { "  <-- not good" },
    );
    Ok((result, ok, pictures))
}

/// Fine detail that all moves, with something big passing in front.
struct Film {
    size: (usize, usize),
    /// Twice as wide and high as the picture.
    world: Vec<u8>,
    /// Pale and smooth, like most things.
    colors: Vec<u8>,
}

impl Film {
    fn new(format: Format) -> Self {
        let (w, h) = (format.width as usize, format.height as usize);
        let world = (0..w * h * 4)
            .map(|i| {
                let (x, y) = (i % (w * 2), i / (w * 2));
                let land = noise(x, y, 180) / 2 + noise(x, y, 40) / 3;
                (land + noise(x, y, 5) / 6) as u8
            })
            .collect();
        let colors = (0..w * h * 2)
            .map(|i| {
                let (x, y) = (i % (w * 2) / 2, i / (w * 2));
                (96 + noise(x + i % 2 * 500, y, 90) / 4) as u8
            })
            .collect();
        Self {
            size: (w, h),
            world,
            colors,
        }
    }

    fn draw(&self, n: u32, out: &mut [u8]) {
        let (w, h) = self.size;
        let place = |speed: usize, span: usize| {
            let at = n as usize * speed % (span * 2);
            if at < span { at } else { span * 2 - at }
        };
        let (light, color) = out.split_at_mut(w * h);
        let (x, y) = (place(9, w), place(5, h));
        for (row, out) in light.chunks_exact_mut(w).enumerate() {
            let from = (row + y) * w * 2 + x;
            out.copy_from_slice(&self.world[from..from + w]);
            if (h / 3..h * 5 / 6).contains(&row) {
                let from = (row + h - y) * w * 2 + w - x;
                out[w / 4..w * 3 / 4].copy_from_slice(&self.world[from..from + w / 2]);
            }
        }
        for (row, out) in color.chunks_exact_mut(w).enumerate() {
            let from = (row + y / 2) * w * 2 + x / 2 * 2;
            out.copy_from_slice(&self.colors[from..from + w]);
        }
    }
}

/// Smooth random values between 0 and 255, `cell` pixels apart.
fn noise(x: usize, y: usize, cell: usize) -> usize {
    let corner = |x: usize, y: usize| {
        let h = (x as u32).wrapping_mul(0x9E37_79B1) ^ (y as u32).wrapping_mul(0x85EB_CA77);
        ((h ^ (h >> 15)).wrapping_mul(0x2C1B_3C6D) >> 24) as usize
    };
    let (cx, cy, fx, fy) = (x / cell, y / cell, x % cell, y % cell);
    let mix = |a: usize, b: usize, f: usize| (a * (cell - f) + b * f) / cell;
    let top = mix(corner(cx, cy), corner(cx + 1, cy), fx);
    let bottom = mix(corner(cx, cy + 1), corner(cx + 1, cy + 1), fx);
    mix(top, bottom, fy)
}
