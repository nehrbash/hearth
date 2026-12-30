//! Loudness by pitch, for sound visualisers.

use anyhow::{Result, ensure};
use std::f32::consts::PI;

pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// Bass needs the long window to tell its notes apart; above `SPLIT` the short one answers sooner.
const LONG: usize = 4096;
const SHORT: usize = 1024;
const SPLIT: f32 = 500.0;
const LOWEST: f32 = 50.0;
const HIGHEST: f32 = 10_000.0;
/// Music carries less the higher it goes, so higher bands are raised by this power of pitch.
const TILT: f32 = 0.55;
/// Below this the sound is silence, which must not be amplified.
const FLOOR: f32 = 1e-4;
const MAX_GAIN: f32 = 60.0;
/// Lifts the quieter bands towards the loudest, as the ear does.
const CURVE: f32 = 0.6;
const ATTACK: f32 = 0.022;
const RELEASE: f32 = 0.14;

/// In place, `re.len()` a power of two.
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let shift = usize::BITS - n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> shift;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut half = 1;
    while half < n {
        for k in 0..half {
            let (sin, cos) = (-PI * k as f32 / half as f32).sin_cos();
            for a in (k..n).step_by(2 * half) {
                let b = a + half;
                let (x, y) = (re[b] * cos - im[b] * sin, re[b] * sin + im[b] * cos);
                (re[b], im[b]) = (re[a] - x, im[a] - y);
                re[a] += x;
                im[a] += y;
            }
        }
        half *= 2;
    }
}

/// The amplitude at each multiple of `RATE / samples.len()`; a full-scale sine gives 1.
fn amplitudes(samples: &[f32]) -> Vec<f32> {
    let n = samples.len();
    let mut re: Vec<f32> = samples
        .iter()
        .enumerate()
        .map(|(i, s)| s * (0.5 - 0.5 * (2.0 * PI * i as f32 / n as f32).cos()))
        .collect();
    let mut im = vec![0.0; n];
    fft(&mut re, &mut im);
    (0..n / 2)
        .map(|i| re[i].hypot(im[i]) * 4.0 / n as f32)
        .collect()
}

pub struct Spectrum {
    bands: usize,
    /// The newest `LONG` samples of each output channel, oldest first.
    history: Vec<Vec<f32>>,
    levels: Vec<f32>,
    gain: f32,
    /// The gain has met its first peak, and from then on rises only slowly.
    settled: bool,
}

impl Spectrum {
    /// `channels` is 1 for both mixed together or 2.
    pub fn new(bands: usize, channels: usize) -> Result<Self> {
        ensure!((1..=256).contains(&bands), "Bands must be 1..256");
        ensure!(
            (1..=CHANNELS).contains(&channels),
            "Channels must be 1 or 2"
        );
        Ok(Self {
            bands,
            history: vec![vec![0.0; LONG]; channels],
            levels: vec![0.0; bands * channels],
            gain: 4.0,
            settled: false,
        })
    }

    /// Takes interleaved stereo samples.
    pub fn push(&mut self, samples: &[f32]) {
        let mixed = self.history.len() == 1;
        for (channel, history) in self.history.iter_mut().enumerate() {
            history.extend(samples.as_chunks::<CHANNELS>().0.iter().map(|frame| {
                let sample = if mixed {
                    (frame[0] + frame[1]) / 2.0
                } else {
                    frame[channel]
                };
                if sample.is_finite() { sample } else { 0.0 }
            }));
            history.drain(..history.len() - LONG);
        }
    }

    pub fn silence(&mut self) {
        for history in &mut self.history {
            history.fill(0.0);
        }
    }

    /// Moves the levels on by `seconds`: 0..1 for each band from the bass up, one channel after
    /// the other.
    pub fn step(&mut self, seconds: f32) -> &[f32] {
        let edge = |band: usize| LOWEST * (HIGHEST / LOWEST).powf(band as f32 / self.bands as f32);
        let mut heard = Vec::with_capacity(self.levels.len());
        for history in &self.history {
            let long = amplitudes(history);
            let short = amplitudes(&history[LONG - SHORT..]);
            for band in 0..self.bands {
                let (low, high) = (edge(band), edge(band + 1));
                let bins = if low < SPLIT { &long } else { &short };
                let width = RATE as f32 / 2.0 / bins.len() as f32;
                let first = (low / width).round() as usize;
                let last = ((high / width).round() as usize).max(first + 1);
                let peak = bins[first..last].iter().copied().fold(0.0, f32::max);
                heard.push(peak * (low / 1000.0).powf(TILT));
            }
        }
        let peak = heard.iter().copied().fold(0.0, f32::max);
        if peak * self.gain > 1.0 {
            self.gain *= (-4.0 * seconds).exp();
            self.settled = true;
        } else if peak > FLOOR {
            let rise = if self.settled { 0.3 } else { 5.0 };
            self.gain = (self.gain * (rise * seconds).exp()).min(MAX_GAIN);
        }
        for (level, heard) in self.levels.iter_mut().zip(heard) {
            let wanted = if heard > FLOOR {
                (heard * self.gain).min(1.0).powf(CURVE)
            } else {
                0.0
            };
            let time = if wanted > *level { ATTACK } else { RELEASE };
            *level += (wanted - *level) * (1.0 - (-seconds / time).exp());
            if *level < 5e-4 {
                *level = 0.0;
            }
        }
        &self.levels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tones(left: f32, right: f32) -> Vec<f32> {
        (0..LONG)
            .flat_map(|i| {
                let at = 2.0 * PI * i as f32 / RATE as f32;
                [0.5 * (at * left).sin(), 0.5 * (at * right).sin()]
            })
            .collect()
    }

    fn loudest(levels: &[f32]) -> usize {
        (0..levels.len())
            .max_by(|a, b| levels[*a].total_cmp(&levels[*b]))
            .expect("levels")
    }

    #[test]
    fn each_channel_is_loud_at_its_own_pitch_and_falls_silent() {
        let mut spectrum = Spectrum::new(13, 2).expect("spectrum");
        spectrum.push(&tones(80.0, 6000.0));
        for _ in 0..240 {
            spectrum.step(1.0 / 60.0);
        }
        let levels = spectrum.step(1.0 / 60.0).to_vec();
        assert_eq!(loudest(&levels[..13]), 1, "{levels:?}");
        assert_eq!(loudest(&levels[13..]), 11, "{levels:?}");
        assert!(levels.iter().any(|level| *level > 0.8), "{levels:?}");
        assert!(levels.iter().all(|level| (0.0..=1.0).contains(level)));
        spectrum.silence();
        for _ in 0..120 {
            spectrum.step(1.0 / 60.0);
        }
        assert!(spectrum.step(1.0 / 60.0).iter().all(|level| *level == 0.0));
    }

    #[test]
    fn every_band_count_finds_its_bins() {
        for bands in [1, 45, 256] {
            let mut spectrum = Spectrum::new(bands, 1).expect("spectrum");
            spectrum.push(&tones(440.0, 440.0));
            assert_eq!(spectrum.step(0.1).len(), bands);
        }
        assert!(Spectrum::new(0, 1).is_err());
    }
}
