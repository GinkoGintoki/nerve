//! Media Foundation, Windows' door to the encoders of NVIDIA, AMD and Intel
//! graphics cards.
//!
//! Graphics cards work on their own time: they send events when they take
//! another picture and when one is finished. Windows' own encoder (for checks
//! only) does one picture at a time instead.

// Every call into Windows is `unsafe`. The objects are counted references
// that the `windows` crate looks after; what's left to us are the buffers,
// which are only touched between `Lock` and `Unlock`.
#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::{ManuallyDrop, transmute};
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, HRESULT, Interface, PCSTR, PWSTR, s, w};

use super::{Encoded, Event, Fill, Format, Kind, Message, OnEvent};
use crate::h264;

/// An encoder that has taken pictures but gives none for this long is stuck.
const STUCK: Duration = Duration::from_secs(2);
/// How much may come out at once, as time at the bitrate the encoder is
/// opened with: after that it must pay back. NVIDIA's choice is seconds: an
/// RTX 5070 Ti sent 23 Mbit/s instead of 10 for seconds at 1440p60. With this
/// it keeps within a few percent, and full pictures (a fifth of a second)
/// still fit; with half of it they get blurry.
const BUFFER: Duration = Duration::from_millis(250);

// ── The library ─────────────────────────────────────────────────────────

type List = unsafe extern "system" fn(
    GUID,
    MFT_ENUM_FLAG,
    *const MFT_REGISTER_TYPE_INFO,
    *const MFT_REGISTER_TYPE_INFO,
    *mut *mut Option<IMFActivate>,
    *mut u32,
) -> HRESULT;
/// What Windows gives for any function, before it gets its real signature.
type Found = unsafe extern "system" fn() -> isize;
type New = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;

type NewBuffer = unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT;
type Startup = unsafe extern "system" fn(u32, u32) -> HRESULT;

/// The few functions we need from mfplat.dll, looked up by hand: the "N"
/// editions of Windows sold in Europe come without it, and a program that
/// simply links it doesn't even start there.
struct Library {
    list: List,
    new_media_type: New,
    new_sample: New,
    new_buffer: NewBuffer,
}

fn library() -> anyhow::Result<&'static Library> {
    static LIBRARY: OnceLock<Result<Library, String>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| load().map_err(|err| format!("{err:#}")))
        .as_ref()
        .map_err(|err| anyhow!("{err}"))
}

fn load() -> anyhow::Result<Library> {
    let module = unsafe { LoadLibraryW(w!("mfplat.dll")) }
        .context("this Windows comes without Media Foundation")?;
    let find = |name: PCSTR| {
        unsafe { GetProcAddress(module, name) }.context("Media Foundation is incomplete")
    };
    // SAFETY: the signatures are those in Windows' mfapi.h.
    unsafe {
        let startup = transmute::<Found, Startup>(find(s!("MFStartup"))?);
        // Stays started until the app ends.
        startup(MF_VERSION, MFSTARTUP_LITE)
            .ok()
            .context("starting Media Foundation")?;
        Ok(Library {
            list: transmute::<Found, List>(find(s!("MFTEnumEx"))?),
            new_media_type: transmute::<Found, New>(find(s!("MFCreateMediaType"))?),
            new_sample: transmute::<Found, New>(find(s!("MFCreateSample"))?),
            new_buffer: transmute::<Found, NewBuffer>(find(s!("MFCreateMemoryBuffer"))?),
        })
    }
}

impl Library {
    fn made<T: Interface>(make: impl FnOnce(*mut *mut c_void) -> HRESULT) -> anyhow::Result<T> {
        let mut made = std::ptr::null_mut();
        make(&mut made).ok()?;
        ensure!(!made.is_null(), "Windows returned nothing");
        // SAFETY: the function succeeded and handed us this reference.
        Ok(unsafe { T::from_raw(made) })
    }

    fn media_type(&self) -> anyhow::Result<IMFMediaType> {
        Self::made(|made| unsafe { (self.new_media_type)(made) })
    }

    /// A sample with an empty buffer of this size.
    fn sample(&self, size: usize) -> anyhow::Result<(IMFSample, IMFMediaBuffer)> {
        let size = u32::try_from(size)?;
        let buffer: IMFMediaBuffer =
            Self::made(|made| unsafe { (self.new_buffer)(size, made) }).context("a buffer")?;
        let sample: IMFSample =
            Self::made(|made| unsafe { (self.new_sample)(made) }).context("a sample")?;
        unsafe { sample.AddBuffer(&buffer)? };
        Ok((sample, buffer))
    }
}

fn join_com() {
    // Fails only if this thread already has another mode, which is fine.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

// ── Finding encoders ────────────────────────────────────────────────────

fn encoders(kind: Kind) -> anyhow::Result<Vec<(String, IMFActivate)>> {
    join_com();
    let library = library()?;
    let video = |subtype| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let (input, output) = (video(MFVideoFormat_NV12), video(MFVideoFormat_H264));
    let flags = match kind {
        Kind::GraphicsCard => MFT_ENUM_FLAG_HARDWARE,
        Kind::Processor => MFT_ENUM_FLAG_SYNCMFT,
    };
    let flags = MFT_ENUM_FLAG(flags.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    let (mut list, mut count) = (std::ptr::null_mut(), 0);
    // SAFETY: on success `list` points to `count` references that are ours,
    // in memory that we must free.
    unsafe {
        (library.list)(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            &input,
            &output,
            &mut list,
            &mut count,
        )
        .ok()
        .context("listing the encoders")?;
        let found = (0..count as usize)
            .filter_map(|n| list.add(n).read())
            .map(|encoder| (name(&encoder), encoder))
            .collect();
        CoTaskMemFree(Some(list as *const c_void));
        Ok(found)
    }
}

fn name(encoder: &IMFActivate) -> String {
    let (mut text, mut length) = (PWSTR::null(), 0);
    // SAFETY: on success `text` is a string that we must free.
    unsafe {
        let key = &MFT_FRIENDLY_NAME_Attribute;
        if encoder
            .GetAllocatedString(key, &mut text, &mut length)
            .is_err()
        {
            return "nameless".into();
        }
        let name = text.to_string().unwrap_or_else(|_| "nameless".into());
        CoTaskMemFree(Some(text.0 as *const c_void));
        name
    }
}

pub fn names(kind: Kind) -> anyhow::Result<Vec<String>> {
    let mut names: Vec<String> = Vec::new();
    for (name, _) in encoders(kind)? {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Ok(names)
}

// ── Encoding ────────────────────────────────────────────────────────────

struct Open {
    library: &'static Library,
    kind: Kind,
    format: Format,
    activate: IMFActivate,
    encoder: IMFTransform,
    controls: Option<ICodecAPI>,
    /// Graphics cards only.
    events: Option<IMFMediaEventGenerator>,
    /// The encoder brings the memory for finished pictures; else its size.
    output_memory: Option<usize>,
    /// For full pictures that come without them.
    headers: Vec<u8>,
}

enum Output {
    Picture(Encoded),
    Nothing,
    /// The encoder changed its mind about the format; ask again.
    Changed,
}

impl Open {
    fn new(kind: Kind, wanted: &str, format: Format) -> anyhow::Result<Self> {
        let library = library()?;
        let (_, activate) = encoders(kind)?
            .into_iter()
            .find(|(name, _)| name == wanted)
            .with_context(|| format!("{wanted} is gone"))?;
        let encoder: IMFTransform = unsafe { activate.ActivateObject()? };
        let mut open = Self {
            library,
            kind,
            format,
            activate,
            controls: encoder.cast().ok(),
            encoder,
            events: None,
            output_memory: None,
            headers: Vec::new(),
        };
        open.set_up()?;
        Ok(open)
    }

    fn set_up(&mut self) -> anyhow::Result<()> {
        let encoder = self.encoder.clone();
        unsafe {
            if let Ok(attributes) = encoder.GetAttributes() {
                if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                    self.events = Some(encoder.cast()?);
                }
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            // Some encoders want to know this before the format, some after.
            self.set_controls(false);
            self.set_formats()?;
            self.set_controls(true);

            let info = encoder.GetOutputStreamInfo(0)?;
            let brings_own =
                MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
            if info.dwFlags & brings_own as u32 == 0 {
                self.output_memory = Some((info.cbSize as usize).max(self.format.picture_size()));
            }
            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        self.remember_headers();
        Ok(())
    }

    /// A live stream: steady bitrate, nothing held back, and full pictures
    /// only when we ask for them.
    fn set_controls(&self, complain: bool) {
        let Some(controls) = &self.controls else {
            return;
        };
        let set = |what: &str, key: &GUID, value: VARIANT| {
            let result = unsafe { controls.SetValue(key, &value) };
            if let Err(err) = &result
                && complain
            {
                log::info!("the encoder doesn't take {what}: {}", err.message());
            }
            result.is_ok()
        };
        let steady = eAVEncCommonRateControlMode_CBR.0 as u32;
        let bitrate = self.format.bitrate;
        set(
            "a steady bitrate",
            &CODECAPI_AVEncCommonRateControlMode,
            steady.into(),
        );
        set(
            "a bitrate",
            &CODECAPI_AVEncCommonMeanBitRate,
            bitrate.into(),
        );
        // Can't be changed later. Not for Windows' own encoder: with a small
        // buffer it goes to the worst quality and stays there.
        if self.kind == Kind::GraphicsCard {
            let bytes = (bitrate as f64 * BUFFER.as_secs_f64() / 8.0) as u32;
            set(
                "a small buffer",
                &CODECAPI_AVEncCommonBufferSize,
                bytes.into(),
            );
        }
        set("low delay", &CODECAPI_AVLowLatencyMode, true.into());
        set(
            "no reordering",
            &CODECAPI_AVEncMPVDefaultBPictureCount,
            0u32.into(),
        );
        // Once an hour, or as rarely as it allows.
        for seconds in [3_600, 300, 60, 10] {
            let pictures = self.format.fps * seconds;
            let what = format!("a full picture only every {seconds} s");
            if set(&what, &CODECAPI_AVEncMPVGOPSize, pictures.into()) {
                break;
            }
        }
    }

    fn set_formats(&self) -> anyhow::Result<()> {
        let pair = |a: u32, b: u32| (a as u64) << 32 | b as u64;
        let Format {
            width, height, fps, ..
        } = self.format;
        let video = |subtype: &GUID| -> anyhow::Result<IMFMediaType> {
            let format = self.library.media_type()?;
            unsafe {
                format.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                format.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                format.SetUINT64(&MF_MT_FRAME_SIZE, pair(width, height))?;
                format.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
                format.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
                format.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            }
            Ok(format)
        };
        let output = video(&MFVideoFormat_H264)?;
        unsafe { output.SetUINT32(&MF_MT_AVG_BITRATE, self.format.bitrate)? };
        // The variant that everything can decode; not every encoder knows its
        // exact name.
        let profiles = [eAVEncH264VProfile_ConstrainedBase, eAVEncH264VProfile_Base];
        let mut result = Ok(());
        for profile in profiles {
            unsafe {
                output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32)?;
                result = self.encoder.SetOutputType(0, &output, 0);
            }
            if result.is_ok() {
                break;
            }
        }
        result.with_context(|| format!("{width}x{height} at {fps} fps"))?;
        let input = video(&MFVideoFormat_NV12)?;
        unsafe { self.encoder.SetInputType(0, &input, 0) }.context("the pictures' format")
    }

    fn remember_headers(&mut self) {
        let key = &MF_MT_MPEG_SEQUENCE_HEADER;
        unsafe {
            let Ok(format) = self.encoder.GetOutputCurrentType(0) else {
                return;
            };
            let Ok(size) = format.GetBlobSize(key) else {
                return;
            };
            let mut blob = vec![0; size as usize];
            if format.GetBlob(key, &mut blob, None).is_ok() {
                self.headers = h264::headers(&blob);
            }
        }
    }

    fn set_bitrate(&mut self, bitrate: u32) {
        self.format.bitrate = bitrate;
        if let Some(controls) = &self.controls {
            let value = VARIANT::from(bitrate);
            let result = unsafe { controls.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &value) };
            if let Err(err) = result {
                log::warn!("the encoder doesn't change its bitrate: {}", err.message());
            }
        }
    }

    fn put(&self, fill: Fill, time_us: i64, full: bool) -> anyhow::Result<()> {
        let size = self.format.picture_size();
        let (sample, buffer) = self.library.sample(size)?;
        unsafe {
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            // SAFETY: the buffer was made with this size, and is ours alone.
            fill(std::slice::from_raw_parts_mut(data, size));
            buffer.Unlock()?;
            buffer.SetCurrentLength(size as u32)?;
            // In units of 100 ns.
            sample.SetSampleTime(time_us * 10)?;
            sample.SetSampleDuration(10_000_000 / self.format.fps as i64)?;
            if full && let Some(controls) = &self.controls {
                let yes = VARIANT::from(1u32);
                if let Err(err) = controls.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &yes) {
                    log::warn!("the encoder makes no full picture: {}", err.message());
                }
            }
            self.encoder
                .ProcessInput(0, &sample, 0)
                .context("handing over a picture")
        }
    }

    fn take(&mut self) -> anyhow::Result<Output> {
        let memory = match self.output_memory {
            Some(size) => Some(self.library.sample(size)?.0),
            None => None,
        };
        let mut output = [MFT_OUTPUT_DATA_BUFFER {
            pSample: ManuallyDrop::new(memory),
            ..Default::default()
        }];
        let mut status = 0;
        let result = unsafe { self.encoder.ProcessOutput(0, &mut output, &mut status) };
        // SAFETY: each is taken once, and `output` isn't used any more.
        let sample = unsafe {
            drop(ManuallyDrop::take(&mut output[0].pEvents));
            ManuallyDrop::take(&mut output[0].pSample)
        };
        match result {
            Ok(()) => {}
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(Output::Nothing),
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                unsafe {
                    let format = self.encoder.GetOutputAvailableType(0, 0)?;
                    self.encoder.SetOutputType(0, &format, 0)?;
                }
                self.remember_headers();
                return Ok(Output::Changed);
            }
            Err(err) => return Err(err).context("taking a finished picture"),
        }
        let sample = sample.context("the encoder finished without a picture")?;
        let (data, full) = unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut data, mut length) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut data, None, Some(&mut length))?;
            // SAFETY: Windows says how many bytes there are.
            let picture = std::slice::from_raw_parts(data, length as usize);
            let ready = h264::ready_to_send(picture, &self.headers);
            buffer.Unlock()?;
            ready
        };
        if data.is_empty() {
            return Ok(Output::Nothing);
        }
        Ok(Output::Picture(Encoded {
            data,
            full,
            time_us: unsafe { sample.GetSampleTime()? } / 10,
        }))
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            let _ = self.encoder.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let end = MFT_MESSAGE_NOTIFY_END_STREAMING;
            let _ = self.encoder.ProcessMessage(end, 0);
            // Ends `listen`, too.
            if let Ok(encoder) = self.encoder.cast::<IMFShutdown>() {
                let _ = encoder.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
    }
}

/// The encoder's events, to the thread that looks after it.
struct Events(IMFMediaEventGenerator);

// SAFETY: encoders with events must work from any thread (Media Foundation's
// rule for "asynchronous MFTs").
unsafe impl Send for Events {}

impl Events {
    /// Waits for it.
    fn next(&self) -> windows::core::Result<(MF_EVENT_TYPE, HRESULT)> {
        unsafe {
            let event = self.0.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))?;
            Ok((MF_EVENT_TYPE(event.GetType()? as i32), event.GetStatus()?))
        }
    }

    fn listen(self, to: Sender<Message>) {
        join_com();
        loop {
            let message = match self.next() {
                Ok((event, _)) if event == METransformNeedInput => Message::Hungry,
                Ok((event, _)) if event == METransformHaveOutput => Message::Finished,
                Ok((event, code)) if event == MEError => Message::Broken(code.message()),
                Ok(_) => continue,
                Err(err) => Message::Broken(err.message()),
            };
            let last = matches!(message, Message::Broken(_));
            if to.send(message).is_err() || last {
                return;
            }
        }
    }
}

/// Run an encoder until told to stop.
pub fn run(
    kind: Kind,
    name: &str,
    format: Format,
    (to_us, messages): (Sender<Message>, Receiver<Message>),
    on_open: &mut dyn FnMut(),
    on_event: &mut OnEvent,
) -> anyhow::Result<()> {
    join_com();
    let mut encoder = Open::new(kind, name, format)?;
    let with_events = encoder.events.is_some();
    if let Some(events) = encoder.events.take() {
        let events = Events(events);
        std::thread::Builder::new()
            .name("nerve-encoder-events".into())
            .spawn(move || events.listen(to_us))?;
    }
    on_open();

    // How many pictures the encoder asked for, and the newest one we have.
    let mut hungry = 0;
    let mut waiting: Option<(Fill, i64, bool)> = None;
    // When the pictures went in that aren't out yet.
    let mut inside = VecDeque::new();
    loop {
        let first = match messages.recv_timeout(STUCK / 4) {
            Ok(message) => Some(message),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        // All that came meanwhile, so that old pictures don't queue up.
        for message in first.into_iter().chain(messages.try_iter()) {
            match message {
                Message::Picture {
                    fill,
                    time_us,
                    full,
                } => {
                    let full = full || waiting.is_some_and(|w| w.2);
                    waiting = Some((fill, time_us, full));
                }
                Message::Bitrate(bitrate) => encoder.set_bitrate(bitrate),
                Message::Hungry => hungry += 1,
                Message::Finished => {
                    if let Output::Picture(picture) = encoder.take()? {
                        inside.pop_front();
                        on_event(Event::Picture(picture));
                    }
                }
                Message::Broken(why) => bail!(why),
                Message::Stop => return Ok(()),
            }
        }
        if (hungry > 0 || !with_events)
            && let Some((fill, time_us, full)) = waiting.take()
        {
            encoder.put(fill, time_us, full)?;
            inside.push_back(Instant::now());
            if with_events {
                hungry -= 1;
            } else {
                loop {
                    match encoder.take()? {
                        Output::Picture(picture) => {
                            inside.pop_front();
                            on_event(Event::Picture(picture));
                        }
                        Output::Changed => {}
                        Output::Nothing => break,
                    }
                }
            }
        }
        // A few may stay inside for good when the pictures stop coming.
        if inside.len() > 8
            && inside
                .front()
                .is_some_and(|t: &Instant| t.elapsed() > STUCK)
        {
            bail!("the encoder is stuck");
        }
    }
}
