//! H.264 encoding on the graphics card, where WebRTC can't do it itself:
//! on Windows. (On macOS and Linux WebRTC uses the graphics card.)

#[cfg(windows)]
mod windows;

#[cfg(windows)]
use windows as system;

#[cfg(not(windows))]
mod system {
    use super::{Format, Kind, Message, OnEvent};

    pub fn names(_kind: Kind) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }

    pub fn run(
        _kind: Kind,
        _name: &str,
        _format: Format,
        _messages: (
            std::sync::mpsc::Sender<Message>,
            std::sync::mpsc::Receiver<Message>,
        ),
        _on_open: &mut dyn FnMut(),
        _on_event: &mut OnEvent,
    ) -> anyhow::Result<()> {
        anyhow::bail!("only on Windows")
    }
}

use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};

/// What encodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    GraphicsCard,
    /// Windows' own encoder, on the processor. Only for checking this code
    /// on computers without a graphics card.
    Processor,
}

/// What goes in and how much may come out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    /// Even numbers.
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Bits per second. Open with the most that will be wanted, and lower
    /// it afterwards: it also decides how big a single picture may get.
    pub bitrate: u32,
}

impl Format {
    /// Bytes of a picture that goes in ("NV12"): a byte of brightness for
    /// each pixel, then two bytes of color for every four pixels.
    pub fn picture_size(&self) -> usize {
        self.width as usize * self.height as usize * 3 / 2
    }
}

/// Writes a picture where the encoder wants it.
pub type Fill = Box<dyn FnOnce(&mut [u8]) + Send>;

pub enum Event {
    Picture(Encoded),
    /// No more pictures will come, and why.
    Failed(String),
}

/// An encoded picture, ready to be sent.
pub struct Encoded {
    pub data: Vec<u8>,
    /// Viewers can start watching with it; the others only describe changes.
    pub full: bool,
    /// As given to [`Encoder::encode`].
    pub time_us: i64,
}

pub type OnEvent = Box<dyn FnMut(Event) + Send>;

#[cfg_attr(not(windows), expect(dead_code))]
enum Message {
    Picture {
        fill: Fill,
        time_us: i64,
        full: bool,
    },
    Bitrate(u32),
    /// The encoder takes another picture.
    Hungry,
    /// The encoder finished a picture.
    Finished,
    Broken(String),
    Stop,
}

/// The encoders of this kind, best first.
pub fn names(kind: Kind) -> anyhow::Result<Vec<String>> {
    system::names(kind)
}

/// The first encoder of this kind that really encodes pictures in this
/// format: drivers sometimes promise more than they do. Takes a moment.
pub fn find(kind: Kind, format: Format) -> anyhow::Result<String> {
    let names = names(kind)?;
    if names.is_empty() {
        bail!("no such encoder here");
    }
    let mut problems = Vec::new();
    for name in names {
        match try_out(kind, &name, format) {
            Ok(()) => return Ok(name),
            Err(err) => problems.push(format!("{name}: {err:#}")),
        }
    }
    Err(anyhow!(problems.join("; ")))
}

fn try_out(kind: Kind, name: &str, format: Format) -> anyhow::Result<()> {
    let (done, results) = mpsc::channel();
    let encoder = Encoder::open(
        kind,
        name,
        format,
        Box::new(move |event| {
            let _ = done.send(event);
        }),
    )?;
    let frame = Duration::from_secs(1) / format.fps;
    for n in 0..6u8 {
        // Grey, getting brighter.
        let fill = Box::new(move |picture: &mut [u8]| picture.fill(100 + n * 8));
        encoder.encode(fill, (frame * n as u32).as_micros() as i64, false);
        std::thread::sleep(frame);
    }
    match results.recv_timeout(Duration::from_secs(3)) {
        Ok(Event::Picture(picture)) if picture.full => Ok(()),
        Ok(Event::Picture(_)) => bail!("starts in the middle"),
        Ok(Event::Failed(why)) => bail!(why),
        Err(_) => bail!("accepts pictures, but nothing comes out"),
    }
}

/// An open encoder, until dropped. Works on a thread of its own.
pub struct Encoder(mpsc::Sender<Message>);

impl Encoder {
    pub fn open(
        kind: Kind,
        name: &str,
        format: Format,
        mut on_event: OnEvent,
    ) -> anyhow::Result<Encoder> {
        let (sender, messages) = mpsc::channel();
        let (opened, result) = mpsc::channel();
        let (name, for_itself) = (name.to_owned(), sender.clone());
        std::thread::Builder::new()
            .name("nerve-encoder".into())
            .spawn(move || {
                let mut open = false;
                let ended = system::run(
                    kind,
                    &name,
                    format,
                    (for_itself, messages),
                    &mut || {
                        open = true;
                        let _ = opened.send(Ok(()));
                    },
                    &mut on_event,
                );
                match ended {
                    Ok(()) => {}
                    Err(err) if open => on_event(Event::Failed(format!("{err:#}"))),
                    Err(err) => drop(opened.send(Err(err))),
                }
            })
            .context("starting the encoder")?;
        result
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| anyhow!("the encoder doesn't start"))??;
        Ok(Encoder(sender))
    }

    /// Encode a picture, as a `full` one if a viewer needs it. If the encoder
    /// is still busy, a newer picture takes the place of one that waits.
    pub fn encode(&self, fill: Fill, time_us: i64, full: bool) {
        let _ = self.0.send(Message::Picture {
            fill,
            time_us,
            full,
        });
    }

    /// Bits per second from now on.
    pub fn set_bitrate(&self, bitrate: u32) {
        let _ = self.0.send(Message::Bitrate(bitrate));
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.0.send(Message::Stop);
    }
}
