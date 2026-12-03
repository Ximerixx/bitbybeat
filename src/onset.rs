//! Транзиентная детекция атак реального времени:
//! - FFT 2048 (`23.4 Гц/бин` @ 48 кГц) + логарифмическое сжатие `ln(1 + γ|X|)`
//! - SuperFlux max-фильтр по частоте (`±1` бин, `lag = 2` хопа; Böck & Widmer, DAFx-13)
//! - Разделение `Kick` (НЧ SuperFlux с анти-широкополосным весом), `Snare` (тело + пружина ×
//!   Spectral Flatness с подавлением чистых хай-хэтов) и `Rythm` (36 лог-полос SuperFlux)
//! - Каузальный адаптивный порог на скользящей медиане + 3-точечный peak picking (задержка 1 хоп = 5.3 мс).

use crate::config::DetectorCfg;
use realfft::{RealFftPlanner, RealToComplex};
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::Arc;

pub const SUPERFLUX_FFT_SIZE: usize = 2048;
const SUPERFLUX_LAG_HOPS: usize = 2;
const HPSS_TIME_HOPS: usize = 7;
const LOG_GAMMA: f32 = 4.0;
const NUM_LOG_BANDS: usize = 36;

/// Выход одного хопа `SuperFluxAnalyzer`: три сырые функции обнаружения атак (ODF).
#[derive(Clone, Copy, Debug, Default)]
pub struct OnsetFeatures {
    pub kick_odf: f32,
    pub snare_odf: f32,
    pub rythm_odf: f32,
}

/// Анализатор Log-SuperFlux на FFT 2048 с 36-полосным лог-фильтрбанком и буфером лага.
pub struct SuperFluxAnalyzer {
    fft: Arc<dyn RealToComplex<f32>>,
    size: usize,
    sample_rate: f32,
    ring: Vec<f32>,
    window: Vec<f32>,
    scratch_in: Vec<f32>,
    scratch_out: Vec<realfft::num_complex::Complex<f32>>,
    cur_mag: Vec<f32>,
    perc_mag: Vec<f32>,
    cur_log: Vec<f32>,
    /// Кольцо последних `HPSS_TIME_HOPS` спектров магнитуд (для каузальной временной медианы HPSS).
    mag_history: VecDeque<Vec<f32>>,
    /// Медленная EMA магнитуды для спектрального отбеливания (Spectral Whitening).
    ema_mag: Vec<f32>,
    /// Кольцо последних `SUPERFLUX_LAG_HOPS` лог-спектров (для max-фильтра с лагом).
    log_history: VecDeque<Vec<f32>>,
    /// 36 лог-полос `(bin_lo, bin_hi)` от 35 Гц до 16 кГц для сбалансированного `rythm` SuperFlux.
    log_bands: Vec<(usize, usize)>,
}

impl SuperFluxAnalyzer {
    pub fn new(sample_rate: f32) -> Self {
        let size = SUPERFLUX_FFT_SIZE;
        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(size);
        let scratch_out = fft.make_output_vec();
        let n_bins = size / 2 + 1;
        let window: Vec<f32> = (0..size)
            .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / size as f32).cos())
            .collect();
        let mut log_history = VecDeque::with_capacity(SUPERFLUX_LAG_HOPS + 1);
        for _ in 0..SUPERFLUX_LAG_HOPS {
            log_history.push_back(vec![0.0f32; n_bins]);
        }
        let mut mag_history = VecDeque::with_capacity(HPSS_TIME_HOPS + 1);
        for _ in 0..HPSS_TIME_HOPS {
            mag_history.push_back(vec![0.0f32; n_bins]);
        }
        let log_bands = build_log_bands(sample_rate, size, NUM_LOG_BANDS, 35.0, 16_000.0);
        Self {
            fft,
            size,
            sample_rate: sample_rate.max(8000.0),
            ring: vec![0.0; size],
            window,
            scratch_in: vec![0.0; size],
            scratch_out,
            cur_mag: vec![0.0; n_bins],
            perc_mag: vec![0.0; n_bins],
            cur_log: vec![0.0; n_bins],
            mag_history,
            ema_mag: vec![0.25; n_bins],
            log_history,
            log_bands,
        }
    }

    pub fn set_sample_rate(&mut self, sr: f32) {
        let sr = sr.max(8000.0);
        if (self.sample_rate - sr).abs() > 1.0 {
            self.sample_rate = sr;
            self.log_bands = build_log_bands(sr, self.size, NUM_LOG_BANDS, 35.0, 16_000.0);
        }
    }

    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.ema_mag.fill(0.25);
        for h in &mut self.mag_history {
            h.fill(0.0);
        }
        for h in &mut self.log_history {
            h.fill(0.0);
        }
    }

    /// Обработать хоп с опциональным каузальным HPSS (Fitzgerald 2010) + Spectral Whitening.
    pub fn process_hop_ex(
        &mut self,
        hop: &[f32],
        kick_hi_hz: f32,
        use_hpss_whitening: bool,
    ) -> OnsetFeatures {
        if hop.is_empty() {
            return OnsetFeatures::default();
        }
        if hop.len() >= self.size {
            self.ring.copy_from_slice(&hop[hop.len() - self.size..]);
        } else {
            self.ring.rotate_left(hop.len());
            let start = self.size - hop.len();
            self.ring[start..].copy_from_slice(hop);
        }

        for i in 0..self.size {
            self.scratch_in[i] = self.ring[i] * self.window[i];
        }
        if self.fft.process(&mut self.scratch_in, &mut self.scratch_out).is_err() {
            return OnsetFeatures::default();
        }

        let n_bins = self.cur_mag.len();
        // Нормируем магнитуды на sqrt(FFT_SIZE) для стабильной шкалы ~0..10
        let mag_scale = 1.0 / (self.size as f32).sqrt();
        for (k, c) in self.scratch_out.iter().enumerate() {
            let m = c.norm() * mag_scale;
            self.cur_mag[k] = m;
        }

        if use_hpss_whitening {
            // Сдвигаем историю магнитуд (6 прошлых + текущий кадр = 7 кадров ≈ 37 мс)
            if let Some(mut recycled) = self.mag_history.pop_front() {
                recycled.copy_from_slice(&self.cur_mag);
                self.mag_history.push_back(recycled);
            }
            for k in 0..n_bins {
                // Временная медиана по 7 последним хопам (тянущийся гармонический фон H)
                let mut t_win = [0.0f32; HPSS_TIME_HOPS];
                for (t_idx, frame) in self.mag_history.iter().enumerate().take(HPSS_TIME_HOPS) {
                    t_win[t_idx] = frame[k];
                }
                let h_est = median7(t_win);

                // Мягкая маска Винера: на СЧ/ВЧ используем частотную медиану ±2 бина, на НЧ — локальную ширину.
                let p_est = if k >= 10 {
                    let mut f_win = [0.0f32; 5];
                    for (off, slot) in (-2isize..=2).zip(f_win.iter_mut()) {
                        let idx = (k as isize + off).clamp(0, (n_bins - 1) as isize) as usize;
                        *slot = self.cur_mag[idx];
                    }
                    f_win.sort_by(f32::total_cmp);
                    f_win[2]
                } else {
                    self.cur_mag[k]
                };
                let p2 = p_est * p_est;
                let h2 = (h_est * 1.15) * (h_est * 1.15);
                let wiener = p2 / (p2 + h2 + 1e-4);
                self.perc_mag[k] = self.cur_mag[k] * wiener;

                // Spectral Whitening (ограниченный коэфф. 0.45..1.8) + логарифмическое сжатие ДО вычитания H
                self.ema_mag[k] = self.ema_mag[k] * 0.995 + self.cur_mag[k] * 0.005;
                let w_gain = (0.35 / self.ema_mag[k].max(0.20)).clamp(0.45, 1.8);
                let cur_lw = (1.0 + LOG_GAMMA * self.cur_mag[k] * w_gain).ln();
                let h_lw = (1.0 + LOG_GAMMA * h_est * w_gain).ln();
                // Подавление гармонического фона в лог-шкале (без взрыва мелкой ряби около 0!)
                self.cur_log[k] = (cur_lw - 0.55 * h_lw).max(0.0);
            }
        } else {
            self.perc_mag.copy_from_slice(&self.cur_mag);
            for k in 0..n_bins {
                self.cur_log[k] = (1.0 + LOG_GAMMA * self.cur_mag[k]).ln();
            }
        }

        let bin_hz = self.sample_rate / self.size as f32;
        let bin_of = |hz: f32| ((hz / bin_hz).round() as usize).clamp(1, n_bins - 1);

        let kick_hi = kick_hi_hz.clamp(95.0, 320.0);
        let b_kick = (bin_of(36.0), bin_of(kick_hi));
        let b_sbody = (bin_of(175.0), bin_of(460.0));
        let b_ssnap = (bin_of(1200.0), bin_of(4800.0));
        let b_hat = (bin_of(6200.0), bin_of(15_500.0));
        let b_mid = (bin_of((kick_hi + 45.0).max(200.0)), bin_of(2000.0));

        // Берём задержанный на `SUPERFLUX_LAG_HOPS` кадр из истории + max-фильтр ±1 бин (Böck & Widmer 2013)
        let ref_log = self.log_history.front().map(|v| v.as_slice()).unwrap_or(&self.cur_log);
        let superflux = |lo: usize, hi: usize| -> f32 {
            let mut sum = 0.0f32;
            for k in lo..=hi {
                let m_prev = ref_log[k.saturating_sub(1)]
                    .max(ref_log[k])
                    .max(ref_log[(k + 1).min(n_bins - 1)]);
                let d = self.cur_log[k] - m_prev;
                if d > 0.0 {
                    sum += d;
                }
            }
            sum / (hi - lo + 1) as f32
        };

        let sf_kick = superflux(b_kick.0, b_kick.1);
        let sf_sbody = superflux(b_sbody.0, b_sbody.1);
        let sf_ssnap = superflux(b_ssnap.0, b_ssnap.1);

        // Полнодиапазонный SuperFlux по 36 лог-полосам (чтобы ВЧ не забивали середину числом бинов!)
        let mut sf_rythm = 0.0f32;
        for &(lo, hi) in &self.log_bands {
            sf_rythm += superflux(lo, hi);
        }
        sf_rythm /= self.log_bands.len().max(1) as f32;

        // Spectral Flatness (Wiener entropy) и Parseval RMS по `perc_mag` (при HPSS — только ударная часть!)
        let spec = &self.perc_mag;
        let band_sfm = |lo: usize, hi: usize| -> f32 {
            let mut ln_s = 0.0f32;
            let mut lin_s = 0.0f32;
            let cnt = (hi - lo + 1) as f32;
            for &m in &spec[lo..=hi] {
                ln_s += (m + 1e-6).ln();
                lin_s += m + 1e-6;
            }
            ((ln_s / cnt).exp() / (lin_s / cnt)).clamp(0.0, 1.0)
        };
        let sfm = band_sfm(b_ssnap.0, b_ssnap.1);
        let low_sfm = band_sfm(b_kick.0, b_kick.1);

        // Parseval RMS-энергия по полосам (`sqrt(sum(m^2))`): не зависит от числа бинов в полосе!
        let band_rms = |lo: usize, hi: usize| -> f32 {
            spec[lo..=hi]
                .iter()
                .map(|&m| m * m)
                .sum::<f32>()
                .sqrt()
        };
        let e_low = band_rms(b_kick.0, b_kick.1);
        let e_sbody = band_rms(b_sbody.0, b_sbody.1);
        let e_mid = band_rms(b_mid.0, b_mid.1);
        let e_snap = band_rms(b_ssnap.0, b_ssnap.1);
        let e_hat = band_rms(b_hat.0, b_hat.1);

        // Kick ODF: НЧ SuperFlux × доминирование низа (Parseval RMS) × широкополосность пинка (low_sfm) × мягкий гейт.
        // Изолированный снейр (e_snap, e_mid >> e_low) давится >25x, тональные ноты баса приглушаются,
        // а ударная бочка (pitch-sweep) и одновременный kick+snare проходят свободно.
        let low_dom = (e_low / (e_low + e_mid * 0.65 + e_snap * 0.70 + 1e-4)).powi(2);
        let low_gate = e_low / (e_low + 0.12);
        let kick_odf = sf_kick * low_dom * low_gate * (0.45 + 0.55 * low_sfm);

        // Snare ODF: пружина × Spectral Flatness (+ тело при наличии пружины) × анти-хайхэт (с учётом тела) × анти-кик.
        let snap_gate = e_snap / (e_snap + 0.10);
        let snare_e = e_snap + 0.75 * e_sbody;
        let hat_reject = (snare_e / (snare_e + e_hat * 1.35 + 1e-4)).powf(1.45);
        let kick_reject = (e_snap / (e_snap + e_low * 0.18 + 1e-4)).clamp(0.04, 1.0);
        let snare_odf = (sf_ssnap * (0.30 + 0.70 * sfm) + 0.32 * sf_sbody * snap_gate)
            * hat_reject
            * kick_reject
            * snap_gate;

        // Сдвигаем историю лог-спектров (переиспользуем буфер без аллокаций!)
        if let Some(mut recycled) = self.log_history.pop_front() {
            recycled.copy_from_slice(&self.cur_log);
            self.log_history.push_back(recycled);
        }

        OnsetFeatures {
            kick_odf,
            snare_odf,
            rythm_odf: sf_rythm,
        }
    }
}

#[inline(always)]
fn median7(mut v: [f32; 7]) -> f32 {
    macro_rules! sw {
        ($a:expr, $b:expr) => {
            if v[$a] > v[$b] {
                v.swap($a, $b);
            }
        };
    }
    sw!(0, 6); sw!(2, 3); sw!(4, 5);
    sw!(0, 2); sw!(1, 4); sw!(3, 6);
    sw!(0, 1); sw!(2, 5); sw!(3, 4);
    sw!(1, 2); sw!(4, 6);
    sw!(2, 3); sw!(4, 5);
    sw!(1, 2); sw!(3, 4); sw!(5, 6);
    v[3]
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

/// Каузальный детектор на скользящей медиане (`θ = α * median + floor`) + 3-точечный peak picking.
#[derive(Clone, Default)]
pub struct MedianPeakDetector {
    window: VecDeque<f32>,
    scratch: Vec<f32>,
    prev2: f32,
    prev1: f32,
    prev1_thr: f32,
    cooldown_s: f32,
    trigger_held: f32,
    silence_since_trigger: f32,
    pub last_threshold: f32,
    pub last_velocity: f32,
}

/// Параметры каузального медианного порога (`θ = alpha * median + floor`).
#[derive(Clone, Copy, Debug)]
pub struct MedianParams {
    pub alpha: f32,
    pub floor: f32,
    pub window_s: f32,
}

impl MedianPeakDetector {
    pub fn reset(&mut self) {
        self.window.clear();
        self.prev2 = 0.0;
        self.prev1 = 0.0;
        self.prev1_thr = 0.0;
        self.cooldown_s = 0.0;
        self.trigger_held = 0.0;
        self.silence_since_trigger = 0.0;
        self.last_threshold = 0.0;
        self.last_velocity = 0.0;
    }

    /// Обработать текущее значение `odf` за шаг `dt`.
    /// Возвращает `(gate, trigger)` как `0.0 / 1.0` (совместимо с `BeatDetector`).
    pub fn process(
        &mut self,
        odf: f32,
        params: MedianParams,
        cfg: &DetectorCfg,
        dt: f32,
        silenced: bool,
    ) -> (f32, f32) {
        let MedianParams { alpha, floor, window_s } = params;
        if !cfg.active {
            self.reset();
            return (0.0, 0.0);
        }
        if self.cooldown_s > 0.0 {
            self.cooldown_s -= dt;
        }

        let target_len = ((window_s.clamp(0.15, 2.5)) / dt.max(1e-4)).round() as usize;
        let target_len = target_len.clamp(8, 512);
        self.window.push_back(odf);
        while self.window.len() > target_len {
            self.window.pop_front();
        }

        // Скользящая медиана (быстро на ~120 точках)
        self.scratch.clear();
        self.scratch.extend(self.window.iter().copied());
        let mid = self.scratch.len() / 2;
        let median = if self.scratch.is_empty() {
            0.0
        } else {
            let (_, m, _) = self.scratch.select_nth_unstable_by(mid, f32::total_cmp);
            *m
        };

        let cur_thr = (alpha.max(0.5) * median + floor.max(1e-4)).max(floor.max(1e-4));
        self.last_threshold = cur_thr;

        // 3-точечный каузальный peak picking (задержка ровно 1 хоп = 5.3 мс!)
        let is_peak = self.prev1 >= self.prev2 && self.prev1 > odf && self.prev1 > self.prev1_thr;
        let mut impulse = 0.0f32;
        if !silenced && is_peak && self.cooldown_s <= 0.0 {
            impulse = 1.0;
            // Минимум 45 мс, даже если retrigger_s == 0 (защита от двойного гребня на одном ударе)
            self.cooldown_s = cfg.retrigger_s.max(0.045);
            self.last_velocity =
                ((self.prev1 - self.prev1_thr) / self.prev1_thr.max(1e-4)).clamp(0.0, 1.0);
        }

        let gate = if !silenced && odf > cur_thr { 1.0 } else { 0.0 };

        let trigger_out = if cfg.trigger_hold_enabled && cfg.trigger_hold_s > 0.0 {
            if impulse > 0.5 {
                self.trigger_held = 1.0;
                self.silence_since_trigger = 0.0;
            } else {
                self.silence_since_trigger += dt;
                if self.silence_since_trigger >= cfg.trigger_hold_s {
                    self.trigger_held = 0.0;
                }
            }
            self.trigger_held
        } else {
            impulse
        };

        self.prev2 = self.prev1;
        self.prev1 = odf;
        self.prev1_thr = cur_thr;

        (gate, trigger_out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_det(retrigger_s: f32) -> DetectorCfg {
        DetectorCfg {
            name: "test".into(),
            threshold: 0.3,
            retrigger_s,
            active: true,
            hysteresis_enabled: false,
            hysteresis: 0.0,
            trigger_hold_enabled: false,
            trigger_hold_s: 0.0,
        }
    }

    #[test]
    fn kick_superflux_fires_over_heavy_sustained_sub_bass() {
        let sr = 48_000.0f32;
        let hop = 256usize;
        let hop_dt = hop as f32 / sr;
        let total = (sr * 4.0) as usize;
        let mut audio = vec![0.0f32; total];

        // Непрерывный громкий саб-бас 55 Гц на протяжении всех 4 секунд!
        for (i, s) in audio.iter_mut().enumerate() {
            let t = i as f32 / sr;
            *s = (2.0 * PI * 55.0 * t).sin() * 0.35;
        }
        // Поверх саб-баса ставим 6 ударов бочки (0.5, 1.0, 1.5, 2.0, 2.5, 3.0 с)
        let kick_times = [0.5f32, 1.0, 1.5, 2.0, 2.5, 3.0];
        for &kt in &kick_times {
            let start = (kt * sr) as usize;
            let mut ph = 0.0f32;
            for i in 0..(0.16 * sr) as usize {
                let idx = start + i;
                if idx >= total {
                    break;
                }
                let t = i as f32 / sr;
                let f = 48.0 + 95.0 * (-t / 0.025).exp();
                ph += 2.0 * PI * f / sr;
                audio[idx] += ph.sin() * (-t / 0.06).exp() * 0.65;
            }
        }

        let mut sf = SuperFluxAnalyzer::new(sr);
        let mut det = MedianPeakDetector::default();
        let dcfg = test_det(0.12);
        let mut hits = Vec::new();
        for (h, chunk) in audio.chunks_exact(hop).enumerate() {
            let feat = sf.process_hop_ex(chunk, 145.0, false);
            let (_, trig) = det.process(
                feat.kick_odf,
                MedianParams { alpha: 2.2, floor: 0.06, window_s: 0.65 },
                &dcfg,
                hop_dt,
                false,
            );
            if trig > 0.5 {
                hits.push(h as f32 * hop_dt);
            }
        }

        // Проверяем, что все 6 бочек пойманы и саб-бас между ними не залипает и не строчит!
        for &kt in &kick_times {
            assert!(
                hits.iter().any(|&h| (h - kt).abs() < 0.055),
                "missed kick at {kt}s; hits={hits:?}"
            );
        }
        assert!(
            hits.len() <= kick_times.len() + 2,
            "too many false positives over sub-bass: hits={hits:?}"
        );
    }

    #[test]
    fn snare_sfm_rejects_pure_hihats_and_catches_snares() {
        let sr = 48_000.0f32;
        let hop = 256usize;
        let hop_dt = hop as f32 / sr;
        let total = (sr * 3.5) as usize;
        let mut audio = vec![0.0f32; total];
        let mut rng: u32 = 0x1357_9BDF;

        // 16-е хай-хэты (9..15 кГц) каждые 0.125 с
        let mut hp_hat = crate::dsp::Biquad::design(crate::config::FilterKind::HighPass, sr, 9000.0, 0.707);
        for step in 2..26 {
            let start = (step as f32 * 0.125 * sr) as usize;
            for i in 0..(0.03 * sr) as usize {
                let idx = start + i;
                if idx >= total {
                    break;
                }
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let w = ((rng >> 16) as f32 / 32768.0) - 1.0;
                audio[idx] += hp_hat.process(w) * (-((i as f32 / sr) / 0.010)).exp() * 0.25;
            }
        }

        // 3 реальных снейра (0.8, 1.8, 2.8 с): тело 210 Гц + пружина 2..5 кГц
        let snare_times = [0.8f32, 1.8, 2.8];
        for &st in &snare_times {
            let start = (st * sr) as usize;
            let mut hp = crate::dsp::Biquad::design(crate::config::FilterKind::HighPass, sr, 1800.0, 0.707);
            let mut lp = crate::dsp::Biquad::design(crate::config::FilterKind::LowPass, sr, 5500.0, 0.707);
            for i in 0..(0.14 * sr) as usize {
                let idx = start + i;
                if idx >= total {
                    break;
                }
                let t = i as f32 / sr;
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let w = ((rng >> 16) as f32 / 32768.0) - 1.0;
                let snap = lp.process(hp.process(w)) * (-t / 0.05).exp() * 0.9;
                let body = (2.0 * PI * 210.0 * t).sin() * (-t / 0.035).exp() * 0.5;
                audio[idx] += snap + body;
            }
        }

        let mut sf = SuperFluxAnalyzer::new(sr);
        let mut det = MedianPeakDetector::default();
        let dcfg = test_det(0.14);
        let mut hits = Vec::new();
        for (h, chunk) in audio.chunks_exact(hop).enumerate() {
            let feat = sf.process_hop_ex(chunk, 145.0, false);
            let (_, trig) = det.process(
                feat.snare_odf,
                MedianParams { alpha: 2.5, floor: 0.06, window_s: 0.65 },
                &dcfg,
                hop_dt,
                false,
            );
            if trig > 0.5 {
                hits.push(h as f32 * hop_dt);
            }
        }

        for &st in &snare_times {
            assert!(
                hits.iter().any(|&h| (h - st).abs() < 0.055),
                "missed snare at {st}s; hits={hits:?}"
            );
        }
        assert!(
            hits.len() <= snare_times.len() + 1,
            "hi-hats triggered false snares: hits={hits:?}"
        );
    }

    #[test]
    fn silence_gate_blocks_triggers() {
        let mut det = MedianPeakDetector::default();
        let dcfg = test_det(0.08);
        let mut fired = 0;
        for v in [0.0, 0.0, 5.0, 0.0, 0.0] {
            let (_, t) = det.process(
                v,
                MedianParams { alpha: 1.5, floor: 0.01, window_s: 0.5 },
                &dcfg,
                0.0053,
                true,
            );
            if t > 0.5 {
                fired += 1;
            }
        }
        assert_eq!(fired, 0);
    }

    #[test]
    fn kick_and_snare_superflux_do_not_cross_bleed() {
        let sr = 48_000.0f32;
        let hop = 256usize;
        let hop_dt = hop as f32 / sr;
        let total = (sr * 3.0) as usize;
        let mut audio = vec![0.0f32; total];
        let mut rng: u32 = 0x2468_ACE1;

        // 2 чистых кика (0.4, 1.0 с)
        for &kt in &[0.4f32, 1.0] {
            let start = (kt * sr) as usize;
            let mut ph = 0.0f32;
            for i in 0..(0.16 * sr) as usize {
                let t = i as f32 / sr;
                let f = 46.0 + 100.0 * (-t / 0.025).exp();
                ph += 2.0 * PI * f / sr;
                audio[start + i] += ph.sin() * (-t / 0.065).exp() * 0.75;
            }
        }
        // 2 чистых снейра (1.8, 2.4 с)
        for &st in &[1.8f32, 2.4] {
            let start = (st * sr) as usize;
            let mut hp = crate::dsp::Biquad::design(crate::config::FilterKind::HighPass, sr, 2000.0, 0.707);
            let mut lp = crate::dsp::Biquad::design(crate::config::FilterKind::LowPass, sr, 6000.0, 0.707);
            for i in 0..(0.14 * sr) as usize {
                let t = i as f32 / sr;
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let w = ((rng >> 16) as f32 / 32768.0) - 1.0;
                audio[start + i] += lp.process(hp.process(w)) * (-t / 0.05).exp() * 0.85
                    + (2.0 * PI * 200.0 * t).sin() * (-t / 0.035).exp() * 0.40;
            }
        }

        let mut sf = SuperFluxAnalyzer::new(sr);
        let mut k_det = MedianPeakDetector::default();
        let mut s_det = MedianPeakDetector::default();
        let dcfg = test_det(0.14);
        let mut k_hits = Vec::new();
        let mut s_hits = Vec::new();
        for (h, chunk) in audio.chunks_exact(hop).enumerate() {
            let feat = sf.process_hop_ex(chunk, 145.0, false);
            let t = h as f32 * hop_dt;
            let (_, kt) = k_det.process(
                feat.kick_odf,
                MedianParams { alpha: 2.2, floor: 0.10, window_s: 0.65 },
                &dcfg,
                hop_dt,
                false,
            );
            let (_, st) = s_det.process(
                feat.snare_odf,
                MedianParams { alpha: 2.2, floor: 0.08, window_s: 0.65 },
                &dcfg,
                hop_dt,
                false,
            );
            if kt > 0.5 {
                k_hits.push(t);
            }
            if st > 0.5 {
                s_hits.push(t);
            }
        }
        assert_eq!(k_hits.len(), 2, "kick bled into snare or missed: {k_hits:?}");
        assert_eq!(s_hits.len(), 2, "snare bled into kick or missed: {s_hits:?}");
        assert!(k_hits.iter().all(|&t| t < 1.3), "kick fired on snare: {k_hits:?}");
        assert!(s_hits.iter().all(|&t| t > 1.6), "snare fired on kick: {s_hits:?}");
    }

    #[test]
    fn hpss_whitening_isolates_drums_over_sustained_saw_bass() {
        let sr = 48_000.0f32;
        let hop = 256usize;
        let hop_dt = hop as f32 / sr;
        let total = (sr * 3.0) as usize;
        let mut audio = vec![0.0f32; total];
        // Плотный гармонический бас (55 Гц + 110 Гц + 165 Гц)
        for (i, s) in audio.iter_mut().enumerate() {
            let t = i as f32 / sr;
            *s = 0.25 * (2.0 * PI * 55.0 * t).sin()
                + 0.14 * (2.0 * PI * 110.0 * t).sin()
                + 0.08 * (2.0 * PI * 165.0 * t).sin();
        }
        let kick_times = [0.6f32, 1.2, 1.8, 2.4];
        for &kt in &kick_times {
            let start = (kt * sr) as usize;
            let mut ph = 0.0f32;
            for i in 0..(0.15 * sr) as usize {
                let t = i as f32 / sr;
                let f = 46.0 + 100.0 * (-t / 0.025).exp();
                ph += 2.0 * PI * f / sr;
                audio[start + i] += ph.sin() * (-t / 0.06).exp() * 0.65;
            }
        }
        let mut sf = SuperFluxAnalyzer::new(sr);
        let mut det = MedianPeakDetector::default();
        let dcfg = test_det(0.14);
        let mut hits = Vec::new();
        for (h, chunk) in audio.chunks_exact(hop).enumerate() {
            let feat = sf.process_hop_ex(chunk, 145.0, true);
            let (_, tr) = det.process(
                feat.kick_odf,
                MedianParams { alpha: 2.0, floor: 0.05, window_s: 0.65 },
                &dcfg,
                hop_dt,
                false,
            );
            if tr > 0.5 {
                hits.push(h as f32 * hop_dt);
            }
        }
        for &kt in &kick_times {
            assert!(hits.iter().any(|&h| (h - kt).abs() < 0.06), "missed kick at {kt}s: {hits:?}");
        }
        assert!(hits.len() <= kick_times.len() + 1, "false positives: {hits:?}");
    }
}
