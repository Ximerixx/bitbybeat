//! Потоковая каузальная TCN-модель (Temporal Convolutional Network) на чистом Rust.
//!
//! - 0 внешних C++/ONNX зависимостей — собирается под Linux, Windows MSVC и Windows GNU (`mingw-w64`).
//! - Веса (~55 КБ, 13 920 параметров) вшиты через `include_bytes!("tcn_weights.bin")`.
//! - Вход: 24 лог-полосы (`35..16000 Гц`) `ln(1 + 4·|X|)` + 24 положительных дельты (`lag = 2` хопа) = 48 фич.
//! - Архитектура: `Conv1d(48->32, k=1)` + 4 каузальных residual-блока (`k=3, d=1,2,4,8`, рецептивное поле 165 мс)
//!   + `Linear(32->3)` → `sigmoid` → вероятности `(p_kick, p_snare, p_rythm)`.

use realfft::{RealFftPlanner, RealToComplex};
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::Arc;

const FFT_SIZE: usize = 2048;
const N_BANDS: usize = 24;
const N_FEATS: usize = N_BANDS * 2;
const HIDDEN: usize = 32;
const N_OUT: usize = 3;
const LOG_GAMMA: f32 = 4.0;
const DILATIONS: [usize; 4] = [1, 2, 4, 8];

static WEIGHTS_BYTES: &[u8] = include_bytes!("tcn_weights.bin");

#[derive(Clone, Copy, Debug, Default)]
pub struct NeuralProbs {
    pub kick: f32,
    pub snare: f32,
    pub rythm: f32,
}

struct BlockWeights {
    w: Vec<f32>, // [32, 32, 3]
    b: [f32; HIDDEN],
}

struct TcnWeights {
    in_w: Vec<f32>, // [32, 48]
    in_b: [f32; HIDDEN],
    blocks: [BlockWeights; 4],
    head_w: Vec<f32>, // [3, 32]
    head_b: [f32; N_OUT],
}

impl TcnWeights {
    fn from_bytes(bytes: &[u8]) -> Self {
        assert_eq!(bytes.len() % 4, 0, "corrupt tcn_weights.bin length");
        let mut floats = bytes
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
        fn take_vec(it: &mut impl Iterator<Item = f32>, n: usize) -> Vec<f32> {
            let v: Vec<f32> = it.take(n).collect();
            assert_eq!(v.len(), n, "unexpected EOF in tcn_weights.bin");
            v
        }
        fn take_arr32(it: &mut impl Iterator<Item = f32>) -> [f32; HIDDEN] {
            let v = take_vec(it, HIDDEN);
            v.try_into().expect("HIDDEN size mismatch")
        }
        fn take_block(it: &mut impl Iterator<Item = f32>) -> BlockWeights {
            // Порядок в файле tcn_weights.bin: (block.conv.weight, block.conv.bias) попарно для каждого блока!
            let w = take_vec(it, HIDDEN * HIDDEN * 3);
            let b = take_arr32(it);
            BlockWeights { w, b }
        }

        let in_w = take_vec(&mut floats, HIDDEN * N_FEATS);
        let in_b = take_arr32(&mut floats);
        let blocks = [
            take_block(&mut floats),
            take_block(&mut floats),
            take_block(&mut floats),
            take_block(&mut floats),
        ];
        let head_w = take_vec(&mut floats, N_OUT * HIDDEN);
        let mut head_b = [0.0f32; N_OUT];
        for slot in &mut head_b {
            *slot = floats.next().expect("EOF in tcn_weights.bin");
        }
        assert!(
            floats.next().is_none(),
            "unexpected trailing bytes in tcn_weights.bin"
        );
        Self {
            in_w,
            in_b,
            blocks,
            head_w,
            head_b,
        }
    }
}

pub struct NeuralTcnAnalyzer {
    fft: Arc<dyn RealToComplex<f32>>,
    sample_rate: f32,
    ring: Vec<f32>,
    window: Vec<f32>,
    scratch_in: Vec<f32>,
    scratch_out: Vec<realfft::num_complex::Complex<f32>>,
    cur_mag: Vec<f32>,
    log_bands: Vec<(usize, usize)>,
    band_hist: VecDeque<[f32; N_BANDS]>,
    weights: TcnWeights,
    /// Кольца истории активаций для каждого из 4 каузальных дилатированных блоков (`len = 2*d + 1`).
    block_hist: [VecDeque<[f32; HIDDEN]>; 4],
}

impl NeuralTcnAnalyzer {
    pub fn new(sample_rate: f32) -> Self {
        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let scratch_out = fft.make_output_vec();
        let n_bins = FFT_SIZE / 2 + 1;
        let window: Vec<f32> = (0..FFT_SIZE)
            .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / FFT_SIZE as f32).cos())
            .collect();
        let sr = sample_rate.max(8000.0);
        let log_bands = build_log_bands(sr, FFT_SIZE, N_BANDS, 35.0, 16_000.0);
        let mut band_hist = VecDeque::with_capacity(3);
        band_hist.push_back([0.0; N_BANDS]);
        band_hist.push_back([0.0; N_BANDS]);
        let block_hist = DILATIONS.map(|d| {
            let cap = 2 * d + 1;
            let mut q = VecDeque::with_capacity(cap);
            for _ in 0..cap {
                q.push_back([0.0; HIDDEN]);
            }
            q
        });
        Self {
            fft,
            sample_rate: sr,
            ring: vec![0.0; FFT_SIZE],
            window,
            scratch_in: vec![0.0; FFT_SIZE],
            scratch_out,
            cur_mag: vec![0.0; n_bins],
            log_bands,
            band_hist,
            weights: TcnWeights::from_bytes(WEIGHTS_BYTES),
            block_hist,
        }
    }

    pub fn set_sample_rate(&mut self, sr: f32) {
        let sr = sr.max(8000.0);
        if (self.sample_rate - sr).abs() > 1.0 {
            self.sample_rate = sr;
            self.log_bands = build_log_bands(sr, FFT_SIZE, N_BANDS, 35.0, 16_000.0);
        }
    }

    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        for b in &mut self.band_hist {
            b.fill(0.0);
        }
        for q in &mut self.block_hist {
            for slot in q.iter_mut() {
                slot.fill(0.0);
            }
        }
    }

    pub fn process_hop(&mut self, hop: &[f32]) -> NeuralProbs {
        if hop.is_empty() {
            return NeuralProbs::default();
        }
        if hop.len() >= FFT_SIZE {
            self.ring.copy_from_slice(&hop[hop.len() - FFT_SIZE..]);
        } else {
            self.ring.rotate_left(hop.len());
            let start = FFT_SIZE - hop.len();
            self.ring[start..].copy_from_slice(hop);
        }

        for i in 0..FFT_SIZE {
            self.scratch_in[i] = self.ring[i] * self.window[i];
        }
        if self.fft.process(&mut self.scratch_in, &mut self.scratch_out).is_err() {
            return NeuralProbs::default();
        }

        let mag_scale = 1.0 / (FFT_SIZE as f32).sqrt();
        for (k, c) in self.scratch_out.iter().enumerate() {
            self.cur_mag[k] = c.norm() * mag_scale;
        }

        let mut band_l = [0.0f32; N_BANDS];
        for (i, &(b0, b1)) in self.log_bands.iter().enumerate() {
            let sum: f32 = self.cur_mag[b0..=b1].iter().sum();
            let mean = sum / (b1 - b0 + 1) as f32;
            band_l[i] = (LOG_GAMMA * mean).ln_1p();
        }

        let ref_l = self.band_hist.front().copied().unwrap_or([0.0; N_BANDS]);
        let mut feats = [0.0f32; N_FEATS];
        feats[..N_BANDS].copy_from_slice(&band_l);
        for i in 0..N_BANDS {
            feats[N_BANDS + i] = (band_l[i] - ref_l[i]).max(0.0);
        }
        self.band_hist.pop_front();
        self.band_hist.push_back(band_l);

        // 1. in_proj: Conv1d(48 -> 32, k=1) + ReLU
        let mut h = [0.0f32; HIDDEN];
        for (o, slot) in h.iter_mut().enumerate() {
            let row = &self.weights.in_w[o * N_FEATS..(o + 1) * N_FEATS];
            let mut acc = self.weights.in_b[o];
            for (c, &x) in row.iter().zip(&feats) {
                acc += c * x;
            }
            *slot = acc.max(0.0);
        }

        // 2. 4 каузальных дилатированных residual-блока
        for (b_idx, &d) in DILATIONS.iter().enumerate() {
            let q = &mut self.block_hist[b_idx];
            q.pop_front();
            q.push_back(h);
            // Индексы каузального ядра k=3 с дилатацией d в буфере длины 2*d+1: [0, d, 2*d]
            let x0 = q[0];
            let x1 = q[d];
            let x2 = q[2 * d];
            let w = &self.weights.blocks[b_idx].w;
            let bias = &self.weights.blocks[b_idx].b;
            let mut next_h = h;
            for o in 0..HIDDEN {
                let mut acc = bias[o];
                let base = o * HIDDEN * 3;
                for c in 0..HIDDEN {
                    let wb = base + c * 3;
                    acc += w[wb] * x0[c] + w[wb + 1] * x1[c] + w[wb + 2] * x2[c];
                }
                next_h[o] = h[o] + acc.max(0.0);
            }
            h = next_h;
        }

        // 3. head: Linear(32 -> 3) + sigmoid
        let mut out = [0.0f32; N_OUT];
        for (o, slot) in out.iter_mut().enumerate().take(N_OUT) {
            let row = &self.weights.head_w[o * HIDDEN..(o + 1) * HIDDEN];
            let mut acc = self.weights.head_b[o];
            for (w, &x) in row.iter().zip(&h) {
                acc += w * x;
            }
            *slot = 1.0 / (1.0 + (-acc).exp());
        }

        NeuralProbs {
            kick: out[0],
            snare: out[1],
            rythm: out[2],
        }
    }
}

fn build_log_bands(sr: f32, fft_size: usize, n_bands: usize, f_lo: f32, f_hi: f32) -> Vec<(usize, usize)> {
    let n_bins = fft_size / 2 + 1;
    let bin_hz = sr.max(8000.0) / fft_size as f32;
    let hi_clamped = f_hi.min(sr * 0.48);
    let ratio = (hi_clamped / f_lo).ln();
    let mut bands = Vec::with_capacity(n_bands);
    for i in 0..n_bands {
        let fa = f_lo * (ratio * (i as f32 / n_bands as f32)).exp();
        let fb = f_lo * (ratio * ((i + 1) as f32 / n_bands as f32)).exp();
        let b0 = ((fa / bin_hz).floor() as usize).clamp(1, n_bins - 1);
        let b1 = ((fb / bin_hz).ceil() as usize).clamp(b0, n_bins - 1);
        bands.push((b0, b1));
    }
    bands
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcn_fires_on_kick_and_snare_over_sub_bass() {
        let sr = 48_000.0f32;
        let hop = 256usize;
        let total = (sr * 3.0) as usize;
        let mut audio = vec![0.0f32; total];
        for (i, s) in audio.iter_mut().enumerate() {
            *s = (2.0 * PI * 55.0 * (i as f32 / sr)).sin() * 0.25;
        }
        // Kick @ 0.6s, 1.4s
        for &kt in &[0.6f32, 1.4] {
            let st = (kt * sr) as usize;
            let mut ph = 0.0f32;
            for i in 0..(0.15 * sr) as usize {
                let t = i as f32 / sr;
                ph += 2.0 * PI * (46.0 + 100.0 * (-t / 0.025).exp()) / sr;
                audio[st + i] += ph.sin() * (-t / 0.06).exp() * 0.65;
            }
        }
        // Snare @ 1.0s, 2.0s
        let mut rng: u32 = 0x1234_5678;
        for &st_s in &[1.0f32, 2.0] {
            let st = (st_s * sr) as usize;
            let mut hp = crate::dsp::Biquad::design(crate::config::FilterKind::HighPass, sr, 2000.0, 0.707);
            let mut lp = crate::dsp::Biquad::design(crate::config::FilterKind::LowPass, sr, 6000.0, 0.707);
            for i in 0..(0.14 * sr) as usize {
                let t = i as f32 / sr;
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let w = ((rng >> 16) as f32 / 32768.0) - 1.0;
                audio[st + i] += lp.process(hp.process(w)) * (-t / 0.05).exp() * 0.85
                    + (2.0 * PI * 205.0 * t).sin() * (-t / 0.035).exp() * 0.45;
            }
        }

        let mut tcn = NeuralTcnAnalyzer::new(sr);
        let mut max_k_kick = 0.0f32;
        let mut max_s_snare = 0.0f32;
        let mut max_k_bg = 0.0f32;
        for (h, chunk) in audio.chunks_exact(hop).enumerate() {
            let p = tcn.process_hop(chunk);
            let t = h as f32 * (hop as f32 / sr);
            if (t - 0.6).abs() < 0.06 || (t - 1.4).abs() < 0.06 {
                max_k_kick = max_k_kick.max(p.kick);
            } else if t > 0.2 && (t - 1.0).abs() > 0.12 && (t - 2.0).abs() > 0.12 {
                max_k_bg = max_k_bg.max(p.kick);
            }
            if (t - 1.0).abs() < 0.06 || (t - 2.0).abs() < 0.06 {
                max_s_snare = max_s_snare.max(p.snare);
            }
        }
        assert!(max_k_kick > 0.85, "kick prob too low: {max_k_kick}");
        assert!(max_s_snare > 0.80, "snare prob too low: {max_s_snare}");
        assert!(max_k_bg < 0.25, "sub-bass bg kick prob too high: {max_k_bg}");
    }
}
