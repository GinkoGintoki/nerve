//! Sound to spectrum and back, and what the network is told about a spectrum.

use std::sync::Arc;

use anyhow::Result;
use realfft::num_complex::Complex32;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use tract_onnx::prelude::Tensor;

use crate::{BANDS, FINE, FRAME, ORDER, RATE};

/// Samples that a spectrum is made from: two frames, so each overlaps the next.
const WINDOW: usize = 2 * FRAME;
/// Frequencies in a spectrum, 50 Hz apart.
const BINS: usize = WINDOW / 2 + 1;
/// The narrowest band, in frequencies.
const NARROWEST: usize = 2;
/// How much of the running averages stays each frame: about a second's worth.
const STAYS: f32 = 0.99;

#[derive(Clone)]
pub struct Spectrum(Vec<Complex32>);

impl Spectrum {
    pub fn silence() -> Self {
        Self(vec![Complex32::ZERO; BINS])
    }

    /// Makes each band as loud as its gain says.
    pub fn weigh(&mut self, widths: &[usize; BANDS], gains: &[f32]) {
        let mut rest = &mut self.0[..];
        for (&width, &gain) in widths.iter().zip(gains) {
            let (band, after) = rest.split_at_mut(width);
            band.iter_mut().for_each(|bin| *bin *= gain);
            rest = after;
        }
    }

    /// Replaces the lowest frequencies by sums of what was heard before and
    /// after, with a complex weight for each: `[frequency][frame][re, im]`.
    pub fn put_together<'a>(
        &mut self,
        heard: impl IntoIterator<Item = &'a Spectrum>,
        weights: &[f32],
    ) {
        self.0[..FINE].fill(Complex32::ZERO);
        for (frame, spectrum) in heard.into_iter().enumerate() {
            let weights = weights.chunks_exact(2).skip(frame).step_by(ORDER);
            for ((sum, bin), weight) in self.0[..FINE].iter_mut().zip(&spectrum.0).zip(weights) {
                *sum += bin * Complex32::new(weight[0], weight[1]);
            }
        }
    }
}

/// Sound to spectrum and back.
pub struct Transform {
    forward: Arc<dyn RealToComplex<f32>>,
    back: Arc<dyn ComplexToReal<f32>>,
    window: Vec<f32>,
    /// The frame before, which the next spectrum starts with.
    before: [f32; FRAME],
    /// What the last spectrum adds to the next frame.
    after: [f32; FRAME],
    sound: Vec<f32>,
    forward_scratch: Vec<Complex32>,
    back_scratch: Vec<Complex32>,
}

impl Transform {
    pub fn new() -> Self {
        let mut planner = RealFftPlanner::<f32>::new();
        let forward = planner.plan_fft_forward(WINDOW);
        let back = planner.plan_fft_inverse(WINDOW);
        // Vorbis' window: overlapping halves add up to one, applied twice.
        let quarter = std::f64::consts::FRAC_PI_2;
        let window = (0..WINDOW)
            .map(|i| (quarter * (i as f64 + 0.5) / FRAME as f64).sin())
            .map(|sin| (quarter * sin * sin).sin() as f32)
            .collect();
        Self {
            forward_scratch: forward.make_scratch_vec(),
            back_scratch: back.make_scratch_vec(),
            forward,
            back,
            window,
            before: [0.0; FRAME],
            after: [0.0; FRAME],
            sound: vec![0.0; WINDOW],
        }
    }

    pub fn forward(&mut self, frame: &[f32; FRAME]) -> Spectrum {
        let sound = self.before.iter().chain(frame);
        for ((out, s), w) in self.sound.iter_mut().zip(sound).zip(&self.window) {
            *out = s * w;
        }
        self.before = *frame;
        let mut spectrum = Spectrum::silence();
        self.forward
            .process_with_scratch(&mut self.sound, &mut spectrum.0, &mut self.forward_scratch)
            .expect("buffers of the right size");
        for bin in &mut spectrum.0 {
            *bin /= WINDOW as f32;
        }
        spectrum
    }

    pub fn back(&mut self, spectrum: &mut Spectrum, frame: &mut [f32; FRAME]) {
        // These two are real by nature; the weights may have turned them.
        spectrum.0[0].im = 0.0;
        spectrum.0[BINS - 1].im = 0.0;
        self.back
            .process_with_scratch(&mut spectrum.0, &mut self.sound, &mut self.back_scratch)
            .expect("buffers of the right size");
        for (s, w) in self.sound.iter_mut().zip(&self.window) {
            *s *= w;
        }
        let (now, next) = self.sound.split_at(FRAME);
        for ((out, now), before) in frame.iter_mut().zip(now).zip(&self.after) {
            *out = now + before;
        }
        self.after.copy_from_slice(next);
    }
}

/// What the network is told: how each frame differs from the last second.
pub struct Features {
    widths: [usize; BANDS],
    /// Average loudness of each band, in dB.
    loudness: Vec<f32>,
    /// Average strength of each of the lowest frequencies.
    strength: Vec<f32>,
}

impl Features {
    pub fn new() -> Self {
        // The averages that the network was trained to start from.
        let line = |from: f32, to: f32, len: usize| {
            let step = (to - from) / (len - 1) as f32;
            (0..len).map(|i| from + i as f32 * step).collect()
        };
        Self {
            widths: widths(),
            loudness: line(-60.0, -90.0, BANDS),
            strength: line(0.001, 0.0001, FINE),
        }
    }

    /// How many frequencies each band has.
    pub fn widths(&self) -> &[usize; BANDS] {
        &self.widths
    }

    /// Loudness of each band, as if the sound were so many times `louder`.
    pub fn bands(&mut self, spectrum: &Spectrum, louder: f32) -> Result<Tensor> {
        let mut rest = &spectrum.0[..];
        let mut out = [0.0; BANDS];
        for ((out, &width), average) in out.iter_mut().zip(&self.widths).zip(&mut self.loudness) {
            let (band, after) = rest.split_at(width);
            rest = after;
            let power = band.iter().map(|bin| bin.norm_sqr()).sum::<f32>() / width as f32;
            let db = (power * louder * louder + 1e-10).log10() * 10.0;
            *average = db * (1.0 - STAYS) + *average * STAYS;
            *out = (db - *average) / 40.0;
        }
        Tensor::from_shape(&[1, 1, 1, BANDS], &out)
    }

    /// The lowest frequencies: first all real parts, then all imaginary ones.
    pub fn fine(&mut self, spectrum: &Spectrum, louder: f32) -> Result<Tensor> {
        let mut out = [0.0; 2 * FINE];
        let (re, im) = out.split_at_mut(FINE);
        for (i, (bin, average)) in spectrum.0.iter().zip(&mut self.strength).enumerate() {
            let bin = bin * louder;
            *average = bin.norm() * (1.0 - STAYS) + *average * STAYS;
            let bin = bin / average.sqrt();
            (re[i], im[i]) = (bin.re, bin.im);
        }
        Tensor::from_shape(&[1, 2, 1, FINE], &out)
    }
}

/// Bands as wide as the ear's: narrow at the bottom, wide at the top.
fn widths() -> [usize; BANDS] {
    const EAR: f32 = 9.265;
    const SPREAD: f32 = 24.7 * EAR;
    let top = EAR * ((RATE / 2) as f32 / SPREAD).ln_1p();
    let mut widths = [0; BANDS];
    let (mut end, mut borrowed) = (0, 0);
    for (i, width) in widths.iter_mut().enumerate() {
        let at = top / BANDS as f32 * (i + 1) as f32;
        let hz = SPREAD * ((at / EAR).exp() - 1.0);
        let next = (hz * WINDOW as f32 / RATE as f32).round() as usize;
        // A band that is too narrow takes from the one after it.
        let own = (next - end) as i32 - borrowed;
        *width = own.max(NARROWEST as i32) as usize;
        borrowed = *width as i32 - own;
        end = next;
    }
    // Everything up to and including the highest frequency.
    let sum: usize = widths.iter().sum();
    widths[BANDS - 1] = widths[BANDS - 1] + BINS - sum;
    widths
}
