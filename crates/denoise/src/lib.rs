//! Strong noise suppression: takes everything out of a microphone's sound
//! that isn't a voice, such as a keyboard, a mouse or a fan.
//!
//! This is DeepFilterNet 3 by Hendrik Schröter, a small neural network, with
//! its trained model as published. The code around the model is a shortened
//! rewrite of the author's `libDF` for exactly one microphone and this one
//! model. Both are used under the MIT licence, see `LICENSE-DeepFilterNet`.
//!
//! Every 10 ms the sound is turned into a spectrum. The network looks at it
//! and says how much of each band is voice (32 bands over the whole range),
//! and up to 4.8 kHz also how to put each frequency together from the last
//! five spectra, which brings back the voice's fine structure.

mod spectrum;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context, Result};
use tract_onnx::prelude::*;
use tract_onnx::tract_hir::infer::ShapeFactoid;
use tract_onnx::tract_hir::shapefactoid;
use tract_pulse::internal::ToDim;
use tract_pulse::model::{PulsedModel, PulsedModelExt};

use spectrum::{Features, Spectrum, Transform};

/// Samples per second that the model was trained with.
pub const RATE: usize = 48_000;
/// Samples in a frame: 10 ms.
pub const FRAME: usize = 480;
/// By how much the sound comes out later than it went in, in samples: the
/// model looks two frames ahead, and spectra overlap by one.
pub const DELAY: usize = 3 * FRAME;

/// Bands that the voice's share is estimated for.
const BANDS: usize = 32;
/// Frequencies, from the lowest, that are put together from several spectra.
const FINE: usize = 96;
/// How many spectra those are put together from.
const ORDER: usize = 5;
/// Frames that the model looks ahead.
const AHEAD: usize = 2;
/// Numbers that the parts of the network hand each other.
const WIDTH: usize = 64;
const HIDDEN: usize = WIDTH * BANDS / 4;

/// Below this the network hears no voice at all, only noise (in dB).
const ONLY_NOISE: f32 = -10.0;
/// After this many such frames in a row the decoders, two thirds of the work,
/// are left out. Not at once: they have a memory, and a voice that starts or
/// pauses comes out worse if they miss what is around it.
const NOISE_FRAMES: u32 = 100;
/// Above this there is no noise, and nothing is changed.
///
/// The original also has a level above which only the fine part is left out.
/// That ruins the voice: the bands were never trained to be right without it.
const NO_NOISE: f32 = 30.0;

/// Mean square of a frame that counts as digital silence.
const SILENT: f32 = 1e-7;
/// After this many silent frames there is nothing left to do.
const SILENT_FRAMES: u32 = 5;

type Plan = TypedSimplePlan<TypedModel>;
type Network = TypedSimpleState<TypedModel, Arc<Plan>>;

/// The network, ready to run. Loading it takes a moment, so it's done once
/// and shared.
pub struct Model {
    encoder: Arc<Plan>,
    bands: Arc<Plan>,
    fine: Arc<Plan>,
}

impl Model {
    /// The model, loading it unless somebody is using it already. Takes a
    /// few hundred milliseconds: not for a thread that has sound waiting.
    pub fn load() -> Result<Arc<Self>> {
        static LOADED: Mutex<Weak<Model>> = Mutex::new(Weak::new());
        let mut loaded = LOADED.lock().unwrap();
        if let Some(model) = loaded.upgrade() {
            return Ok(model);
        }
        let model = Arc::new(Self::read()?);
        *loaded = Arc::downgrade(&model);
        Ok(model)
    }

    fn read() -> Result<Self> {
        Ok(Self {
            encoder: plan(
                include_bytes!("../model/enc.onnx"),
                &[
                    ("feat_erb", &|s| shapefactoid!(1, 1, s, BANDS)),
                    ("feat_spec", &|s| shapefactoid!(1, 2, s, FINE)),
                ],
                &["e0", "e1", "e2", "e3", "emb", "c0", "lsnr"],
            )
            .context("the model's encoder")?,
            bands: plan(
                include_bytes!("../model/erb_dec.onnx"),
                &[
                    ("emb", &|s| shapefactoid!(1, s, HIDDEN)),
                    ("e3", &|s| shapefactoid!(1, WIDTH, s, (BANDS / 4))),
                    ("e2", &|s| shapefactoid!(1, WIDTH, s, (BANDS / 4))),
                    ("e1", &|s| shapefactoid!(1, WIDTH, s, (BANDS / 2))),
                    ("e0", &|s| shapefactoid!(1, WIDTH, s, BANDS)),
                ],
                &["m"],
            )
            .context("the model's decoder for bands")?,
            fine: plan(
                include_bytes!("../model/df_dec.onnx"),
                &[
                    ("emb", &|s| shapefactoid!(1, s, HIDDEN)),
                    ("c0", &|s| shapefactoid!(1, WIDTH, s, FINE)),
                ],
                &["coefs"],
            )
            .context("the model's decoder for frequencies")?,
        })
    }
}

/// An input's name, and its shape for a given number of frames.
type Input<'a> = (&'a str, &'a dyn Fn(Symbol) -> ShapeFactoid);

/// Prepares one part of the network for one frame at a time.
fn plan(onnx: &[u8], inputs: &[Input], outputs: &[&str]) -> Result<Arc<Plan>> {
    let mut model = tract_onnx::onnx()
        .with_ignore_output_shapes(true)
        .model_for_read(&mut &onnx[..])?;
    let frames = model.symbols.sym("S");
    for (i, (_, shape)) in inputs.iter().enumerate() {
        let fact = InferenceFact::dt_shape(f32::datum_type(), shape(frames.clone()));
        model = model.with_input_fact(i, fact)?;
    }
    model = model
        .with_input_names(inputs.iter().map(|(name, _)| name))?
        .with_output_names(outputs)?;
    model.analyse(true)?;
    let mut model = model.into_typed()?;
    model.declutter()?;
    let model = PulsedModel::new(&model, frames, &1.to_dim())?.into_typed()?;
    Ok(Arc::new(model.into_optimized()?.into_runnable()?))
}

/// Cleans one microphone's sound, frame by frame.
pub struct Denoiser {
    encoder: Network,
    bands: Network,
    fine: Network,
    transform: Transform,
    features: Features,
    /// The last spectra, oldest first.
    heard: VecDeque<Spectrum>,
    silent_frames: u32,
    /// How many frames in a row had no voice in them.
    noise_frames: u32,
}

impl Denoiser {
    pub fn new(model: &Model) -> Result<Self> {
        Ok(Self {
            encoder: SimpleState::new(model.encoder.clone())?,
            bands: SimpleState::new(model.bands.clone())?,
            fine: SimpleState::new(model.fine.clone())?,
            transform: Transform::new(),
            features: Features::new(),
            heard: vec![Spectrum::silence(); ORDER].into(),
            silent_frames: 0,
            noise_frames: 0,
        })
    }

    /// Replaces a frame with the clean sound from [`DELAY`] samples ago.
    /// Samples are between -1 and 1.
    pub fn process(&mut self, frame: &mut [f32; FRAME]) -> Result<()> {
        let power = frame.iter().map(|s| s * s).sum::<f32>() / FRAME as f32;
        if power >= SILENT {
            self.silent_frames = 0;
        } else if self.silent_frames < SILENT_FRAMES {
            self.silent_frames += 1;
        } else {
            // Everything before has come out already.
            frame.fill(0.0);
            return Ok(());
        }

        let newest = self.transform.forward(frame);
        let level = self.features.bands(&newest)?;
        let shape = self.features.fine(&newest)?;
        self.heard.pop_front();
        self.heard.push_back(newest);
        let mut clean = self.estimate(level, shape)?;
        self.transform.back(&mut clean, frame);
        // The network remembers what it computed, so this would never end.
        let sound = frame.iter().all(|s| s.is_finite());
        sound.then_some(()).context("the network got lost")
    }

    /// The voice in the spectrum from [`AHEAD`] frames ago.
    fn estimate(&mut self, level: Tensor, shape: Tensor) -> Result<Spectrum> {
        let mut clean = self.heard[ORDER - 1 - AHEAD].clone();
        let mut found = self.encoder.run(tvec!(level.into(), shape.into()))?;
        let mut next = || found.pop().context("too few outputs");
        let voice_to_noise = *next()?.to_scalar::<f32>()?;
        let (c0, emb) = (next()?, next()?);
        let (e3, e2, e1, e0) = (next()?, next()?, next()?, next()?);

        if voice_to_noise >= ONLY_NOISE {
            self.noise_frames = 0;
        } else if self.noise_frames < NOISE_FRAMES {
            self.noise_frames += 1;
        } else {
            return Ok(Spectrum::silence());
        }
        if voice_to_noise > NO_NOISE {
            return Ok(clean);
        }
        let gains = self.bands.run(tvec!(emb.clone(), e3, e2, e1, e0))?;
        clean.weigh(self.features.widths(), gains[0].as_slice::<f32>()?);
        let weights = self.fine.run(tvec!(emb, c0))?;
        clean.put_together(&self.heard, weights[0].as_slice::<f32>()?);
        Ok(clean)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speech() -> Vec<f32> {
        let speech = include_bytes!("../testdata/speech.raw").chunks_exact(2);
        let speech = speech.map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32_768.0);
        speech.flat_map(|s| [s; 2]).collect()
    }

    fn cleaned(denoiser: &mut Denoiser, sound: &[f32]) -> Vec<f32> {
        let mut out = Vec::new();
        for frame in sound.chunks_exact(FRAME) {
            let mut frame = frame.try_into().unwrap();
            denoiser.process(&mut frame).unwrap();
            out.extend(frame);
        }
        out
    }

    #[test]
    fn a_voice_comes_out_as_it_was_a_little_later() {
        let mut denoiser = Denoiser::new(&Model::load().unwrap()).unwrap();
        let sound = speech();
        let out = cleaned(&mut denoiser, &sound);
        // How alike the two are when one is moved by so many samples.
        let alike = |delay: usize| {
            let (a, b) = (&sound[RATE..3 * RATE], &out[RATE + delay..]);
            let product = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f32>();
            let b = &b[..a.len()];
            product(a, b) / (product(a, a) * product(b, b)).sqrt()
        };
        let best = (0..200)
            .map(|i| i * 12)
            .max_by(|a, b| alike(*a).total_cmp(&alike(*b)));
        println!("alike: {} after {best:?} samples", alike(DELAY));
        assert_eq!(best, Some(DELAY));
        assert!(alike(DELAY) > 0.95);
    }

    #[test]
    fn a_fan_disappears_and_silence_stays_silence() {
        let mut denoiser = Denoiser::new(&Model::load().unwrap()).unwrap();
        let mut random = 1u32;
        let fan: Vec<f32> = (0..3 * RATE)
            .map(|_| {
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                (random as f32 / u32::MAX as f32 - 0.5) * 0.05
            })
            .collect();
        let out = cleaned(&mut denoiser, &fan);
        let power = |sound: &[f32]| sound[RATE..].iter().map(|s| s * s).sum::<f32>();
        let less = 10.0 * (power(&fan) / power(&out).max(1e-12)).log10();
        println!("the fan is {less:.0} dB quieter");
        assert!(less > 30.0);
        let silence = cleaned(&mut denoiser, &[0.0; 20 * FRAME]);
        assert!(silence[10 * FRAME..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn whoever_comes_next_uses_the_same_model() {
        let first = Model::load().unwrap();
        assert!(Arc::ptr_eq(&first, &Model::load().unwrap()));
    }
}
