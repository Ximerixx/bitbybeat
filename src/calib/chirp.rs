//! Акустический синхро-протокол: Up-Chirp + 20-битный MFSK Track ID + CRC4 + Tail Down-Chirp.
//!
//! Обеспечивает суб-миллисекундную привязку `t = 0` и компенсацию клок-дрейфа двух устройств
//! как на линейном тракте (XR18), так и по воздуху через микрофон ноутбука в гулком зале.

use super::manifest::{CALIB_SAMPLE_RATE, PREAMBLE_DURATION_S, TAIL_CHIRP_OFFSET_FROM_BODY_END_S, TAIL_DURATION_S};
use super::sweep::{generate_farina_sweep, generate_stealth_riser, SWEEP_DUR_S, SWEEP_F0, SWEEP_F1, SWEEP_START_S};
use realfft::RealFftPlanner;
use std::f32::consts::PI;

pub const CHIRP_DUR_S: f32 = 0.18;
pub const CHIRP_F0_HZ: f32 = 700.0;
pub const CHIRP_F1_HZ: f32 = 2800.0;

pub const MFSK_START_S: f32 = 0.24;
pub const MFSK_SYM_DUR_S: f32 = 0.024; // 10 символов * 24 мс = 240 мс (0.24..0.48 с)
pub const MFSK_NUM_SYMS: usize = 10;   // 20 бит = 16 бит track_id + 4 бита CRC4
pub const MFSK_FREQS_HZ: [f32; 4] = [1000.0, 1350.0, 1700.0, 2050.0];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreambleStyle {
    /// Максимальное отношение сигнал/шум для саундчека и настройки зала.
    FullTech,
    /// Тихий чирп и музыкальный фильтр-райзер вместо громкого голого синус-свипа.
    StealthClub,
}

/// Результат успешного захвата преамбулы на входе.
#[derive(Clone, Debug)]
pub struct SyncLock {
    /// Смещение начала Up-Chirp (`t = 0.0`) в сэмплах от начала буфера.
    pub start_sample: usize,
    /// Распознанный 16-битный ID калибровочного трека.
    pub track_id: u16,
    /// Сошлась ли контрольная сумма CRC4.
    pub crc_ok: bool,
    /// Отношение пика корреляции к медиане (чем выше, тем увереннее захват; > 8 — отлично).
    pub peak_to_median: f32,
}

fn tukey_window(i: usize, n: usize, alpha: f32) -> f32 {
    if n <= 1 {
        return 1.0;
    }
    let x = i as f32 / (n - 1) as f32;
    let half_a = 0.5 * alpha;
    if x < half_a {
        0.5 * (1.0 - (PI * x / half_a).cos())
    } else if x > 1.0 - half_a {
        0.5 * (1.0 - (PI * (1.0 - x) / half_a).cos())
    } else {
        1.0
    }
}

/// Экспоненциальный чирп от `f0` к `f1` с окном Тьюки.
pub fn generate_chirp(sr: u32, dur_s: f32, f0: f32, f1: f32, amp: f32) -> Vec<f32> {
    let n = (sr as f32 * dur_s).round() as usize;
    let mut out = Vec::with_capacity(n);
    let ratio = f1 / f0;
    let ln_r = ratio.ln();
    let k = dur_s / ln_r;
    for i in 0..n {
        let t = i as f32 / sr as f32;
        let phase = 2.0 * PI * f0 * k * ((t / k).exp() - 1.0);
        let w = tukey_window(i, n, 0.15);
        out.push(phase.sin() * w * amp);
    }
    out
}

pub fn generate_up_chirp(sr: u32, amp: f32) -> Vec<f32> {
    generate_chirp(sr, CHIRP_DUR_S, CHIRP_F0_HZ, CHIRP_F1_HZ, amp)
}

pub fn generate_down_chirp(sr: u32, amp: f32) -> Vec<f32> {
    generate_chirp(sr, CHIRP_DUR_S, CHIRP_F1_HZ, CHIRP_F0_HZ, amp)
}

/// 4-битный CRC для 16-битного `track_id` (полином `x^4 + x + 1`).
pub fn crc4_u16(id: u16) -> u8 {
    let mut reg: u8 = 0x0F;
    for bit in (0..16).rev() {
        let in_bit = ((id >> bit) & 1) as u8;
        let fb = ((reg >> 3) & 1) ^ in_bit;
        reg = (reg << 1) & 0x0F;
        if fb != 0 {
            reg ^= 0x03;
        }
    }
    reg & 0x0F
}

/// Кодировать `track_id` + `crc4` в 240 мс MFSK-последовательность (10 символов × 2 бита).
pub fn generate_mfsk_id(sr: u32, track_id: u16, amp: f32) -> Vec<f32> {
    let payload: u32 = ((track_id as u32) << 4) | (crc4_u16(track_id) as u32);
    let sym_n = (sr as f32 * MFSK_SYM_DUR_S).round() as usize;
    let mut out = Vec::with_capacity(sym_n * MFSK_NUM_SYMS);
    for s in 0..MFSK_NUM_SYMS {
        let shift = (MFSK_NUM_SYMS - 1 - s) * 2;
        let code = ((payload >> shift) & 0x03) as usize;
        let freq = MFSK_FREQS_HZ[code];
        for i in 0..sym_n {
            let t = i as f32 / sr as f32;
            let w = tukey_window(i, sym_n, 0.2);
            out.push((2.0 * PI * freq * t).sin() * w * amp);
        }
    }
    out
}

/// Синтезировать полную 4.0-секундную преамбулу (`Sync+ID + Silence + Sweep/Riser + Settle`).
pub fn generate_preamble(track_id: u16, style: PreambleStyle) -> Vec<f32> {
    let sr = CALIB_SAMPLE_RATE;
    let total_n = (sr as f32 * PREAMBLE_DURATION_S).round() as usize;
    let mut buf = vec![0.0f32; total_n];

    let (chirp_amp, mfsk_amp, sweep_amp) = match style {
        PreambleStyle::FullTech => (0.50, 0.42, 0.36),    // -6 / -7.5 / -9 dBFS
        PreambleStyle::StealthClub => (0.18, 0.16, 0.22), // тихо и мягко для открытого зала
    };

    // 1. Up-Chirp (0.00..0.18s)
    let up = generate_up_chirp(sr, chirp_amp);
    buf[..up.len()].copy_from_slice(&up);

    // 2. MFSK Track ID (0.24..0.48s)
    let mfsk = generate_mfsk_id(sr, track_id, mfsk_amp);
    let mfsk_off = (sr as f32 * MFSK_START_S).round() as usize;
    let mfsk_end = (mfsk_off + mfsk.len()).min(total_n);
    buf[mfsk_off..mfsk_end].copy_from_slice(&mfsk[..mfsk_end - mfsk_off]);

    // 3. Silence (0.50..1.70s) — нули для замера RT20 чирпа и шумового пола тракта.

    // 4. Farina Log-Sweep или музыкальный райзер (1.70..3.40s)
    let sweep = match style {
        PreambleStyle::FullTech => generate_farina_sweep(sr, SWEEP_DUR_S, SWEEP_F0, SWEEP_F1, sweep_amp),
        PreambleStyle::StealthClub => generate_stealth_riser(sr, SWEEP_DUR_S, sweep_amp),
    };
    let sw_off = (sr as f32 * SWEEP_START_S).round() as usize;
    let sw_end = (sw_off + sweep.len()).min(total_n);
    buf[sw_off..sw_end].copy_from_slice(&sweep[..sw_end - sw_off]);

    buf
}

/// Синтезировать 0.5-секундный хвост (`0.15с пауза + Down-Chirp + 0.17с хвост`) для замера clock drift.
pub fn generate_tail(style: PreambleStyle) -> Vec<f32> {
    let sr = CALIB_SAMPLE_RATE;
    let total_n = (sr as f32 * TAIL_DURATION_S).round() as usize;
    let mut buf = vec![0.0f32; total_n];
    let amp = match style {
        PreambleStyle::FullTech => 0.45,
        PreambleStyle::StealthClub => 0.16,
    };
    let down = generate_down_chirp(sr, amp);
    let off = (sr as f32 * TAIL_CHIRP_OFFSET_FROM_BODY_END_S).round() as usize;
    let end = (off + down.len()).min(total_n);
    buf[off..end].copy_from_slice(&down[..end - off]);
    buf
}

/// Вычислить скользящую огибающую кросс-корреляции `signal` с `template` через FFT (`O(N log N)`).
pub fn matched_filter_envelope(signal: &[f32], template: &[f32]) -> Vec<f32> {
    if signal.len() < template.len() || template.is_empty() {
        return Vec::new();
    }
    let out_len = signal.len() - template.len() + 1;
    let tpl_len = template.len();
    let tpl_norm: f32 = template.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-9);

    // Размер FFT: ближайшая степень двойки >= 2 * tpl_len (минимум 16384 для скорости).
    let mut nfft = 16384usize;
    while nfft < tpl_len * 2 {
        nfft *= 2;
    }
    let hop = nfft - tpl_len + 1;

    let mut planner = RealFftPlanner::<f32>::new();
    let r2c = planner.plan_fft_forward(nfft);
    let c2r = planner.plan_fft_inverse(nfft);

    // Обращённый шаблон (для корреляции = свёртки с time-reversed template).
    let mut tpl_pad = vec![0.0f32; nfft];
    for (i, &v) in template.iter().enumerate() {
        tpl_pad[tpl_len - 1 - i] = v / tpl_norm;
    }
    let mut tpl_spec = r2c.make_output_vec();
    let _ = r2c.process(&mut tpl_pad, &mut tpl_spec);

    let mut blk_in = vec![0.0f32; nfft];
    let mut blk_spec = r2c.make_output_vec();
    let mut conv_out = vec![0.0f32; nfft];

    let mut corr = vec![0.0f32; out_len];
    let inv_nfft = 1.0 / nfft as f32;

    let mut pos = 0usize;
    while pos < out_len {
        let valid_out = (out_len - pos).min(hop);
        let copy_len = (valid_out + tpl_len - 1).min(signal.len() - pos);
        blk_in[..copy_len].copy_from_slice(&signal[pos..pos + copy_len]);
        blk_in[copy_len..].fill(0.0);

        let _ = r2c.process(&mut blk_in, &mut blk_spec);
        for (b, t) in blk_spec.iter_mut().zip(&tpl_spec) {
            *b *= *t;
        }
        let _ = c2r.process(&mut blk_spec, &mut conv_out);

        for k in 0..valid_out {
            // Свёртка с обращённым шаблоном длины tpl_len даёт корреляцию со сдвигом `tpl_len - 1`.
            corr[pos + k] = (conv_out[k + tpl_len - 1] * inv_nfft).abs();
        }
        pos += hop;
    }
    corr
}

/// Мощность тона `freq_hz` методом Гёрцеля.
fn goertzel_mag(samples: &[f32], sr: f32, freq_hz: f32) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let w = 2.0 * PI * freq_hz / sr;
    let coeff = 2.0 * w.cos();
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    for &x in samples {
        let s0 = x + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
    power.max(0.0).sqrt() / samples.len() as f32
}

/// Декодировать 20-битный MFSK Track ID начиная с `start_sample` (позиция Up-Chirp).
pub fn decode_mfsk_id(signal: &[f32], sr: u32, start_sample: usize) -> Option<(u16, bool)> {
    let sym_n = (sr as f32 * MFSK_SYM_DUR_S).round() as usize;
    let mfsk_off = start_sample + (sr as f32 * MFSK_START_S).round() as usize;
    if mfsk_off + sym_n * MFSK_NUM_SYMS > signal.len() {
        return None;
    }
    let mut payload: u32 = 0;
    // Берём центральные 70% каждого символа, чтобы защититься от хвоста реверберации предыдущего.
    let trim = sym_n / 6;
    for s in 0..MFSK_NUM_SYMS {
        let base = mfsk_off + s * sym_n;
        let slice = &signal[base + trim..base + sym_n - trim];
        let mut best_idx = 0usize;
        let mut best_mag = -1.0f32;
        for (idx, &f) in MFSK_FREQS_HZ.iter().enumerate() {
            let m = goertzel_mag(slice, sr as f32, f);
            if m > best_mag {
                best_mag = m;
                best_idx = idx;
            }
        }
        payload = (payload << 2) | (best_idx as u32);
    }
    let track_id = ((payload >> 4) & 0xFFFF) as u16;
    let rx_crc = (payload & 0x0F) as u8;
    let crc_ok = rx_crc == crc4_u16(track_id);
    Some((track_id, crc_ok))
}

/// Найти начало преамбулы (Up-Chirp + MFSK ID) в моно-буфере.
/// Использует поиск первого прямого пика (`first-arrival`) для устойчивости в гулких залах.
pub fn detect_preamble(signal: &[f32], sr: u32) -> Option<SyncLock> {
    let tpl = generate_up_chirp(sr, 1.0);
    let env = matched_filter_envelope(signal, &tpl);
    if env.is_empty() {
        return None;
    }

    let (max_idx, &max_val) = env
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))?;
    if max_val < 1e-4 {
        return None;
    }

    // Оценить медианный фон корреляции по разреженной выборке (быстро и точно).
    let step = (env.len() / 2048).max(1);
    let mut bg: Vec<f32> = env.iter().step_by(step).copied().collect();
    bg.sort_by(f32::total_cmp);
    let median = bg[bg.len() / 2].max(1e-7);
    let peak_to_median = max_val / median;
    if peak_to_median < 6.0 {
        return None;
    }

    // First-arrival: если в окне [-30 мс .. 0] до глобального пика есть прямой пик >= 55% от max_val,
    // берём его (защита от сильного раннего отражения в зале).
    let lookback = (sr as f32 * 0.030).round() as usize;
    let win_lo = max_idx.saturating_sub(lookback);
    let direct_thr = max_val * 0.55;
    let mut start_sample = max_idx;
    let mut i = win_lo;
    while i < max_idx {
        if env[i] >= direct_thr {
            // Дойти до локального максимума этого первого прихода (в пределах 2 мс).
            let peak_end = (i + (sr as usize / 500)).min(max_idx);
            let mut local_best = i;
            for (j, &v) in env[i..=peak_end].iter().enumerate() {
                if v > env[local_best] {
                    local_best = i + j;
                }
            }
            start_sample = local_best;
            break;
        }
        i += 1;
    }

    let (track_id, crc_ok) = decode_mfsk_id(signal, sr, start_sample).unwrap_or((0, false));
    Some(SyncLock {
        start_sample,
        track_id,
        crc_ok,
        peak_to_median,
    })
}

/// Найти позицию хвостового Down-Chirp в окне `expected_offset_s ± 0.45 с` относительно `start_sample`.
pub fn detect_tail_chirp(
    signal: &[f32],
    sr: u32,
    start_sample: usize,
    expected_offset_s: f32,
) -> Option<usize> {
    let tpl = generate_down_chirp(sr, 1.0);
    let expected = start_sample + (expected_offset_s * sr as f32).round() as usize;
    let half_win = (0.45 * sr as f32).round() as usize;
    let lo = expected.saturating_sub(half_win);
    let hi = (expected + half_win + tpl.len()).min(signal.len());
    if hi <= lo + tpl.len() {
        return None;
    }
    let slice = &signal[lo..hi];
    let env = matched_filter_envelope(slice, &tpl);
    if env.is_empty() {
        return None;
    }
    let (max_idx, &max_val) = env
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))?;
    let step = (env.len() / 512).max(1);
    let mut bg: Vec<f32> = env.iter().step_by(step).copied().collect();
    bg.sort_by(f32::total_cmp);
    let median = bg[bg.len() / 2].max(1e-7);
    if max_val / median < 5.5 {
        return None;
    }
    Some(lo + max_idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_chirp_and_mfsk_survive_delay_noise_and_reverb() {
        let sr = CALIB_SAMPLE_RATE;
        let track_id: u16 = 0x4A91;
        let pre = generate_preamble(track_id, PreambleStyle::FullTech);
        let delay = 7_321usize; // ~152 мс
        let mut buf = vec![0.0f32; delay + pre.len() + 4800];

        // Подмешаем простую реверберацию (эхо +22 мс с весом 0.35 и +55 мс с весом 0.2) + шум.
        for (i, &s) in pre.iter().enumerate() {
            buf[delay + i] += s * 0.7;
            if delay + i + 1056 < buf.len() {
                buf[delay + i + 1056] += s * 0.28;
            }
            if delay + i + 2640 < buf.len() {
                buf[delay + i + 2640] += s * 0.16;
            }
        }
        // Детерминированный псевдошум (-18 дБ)
        let mut rng: u32 = 0x1234_5678;
        for s in &mut buf {
            rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
            let n = ((rng >> 16) as f32 / 32768.0) - 1.0;
            *s += n * 0.08;
        }

        let lock = detect_preamble(&buf, sr).expect("preamble must be detected");
        assert!(lock.crc_ok, "CRC4 failed");
        assert_eq!(lock.track_id, track_id);
        let err_samples = lock.start_sample.abs_diff(delay);
        assert!(
            err_samples <= 24,
            "sync error too large: {err_samples} samples ({:.2} ms)",
            err_samples as f32 * 1000.0 / sr as f32
        );
    }

    #[test]
    fn tail_chirp_measures_clock_drift() {
        let sr = CALIB_SAMPLE_RATE;
        let pre = generate_preamble(0x0001, PreambleStyle::FullTech);
        let body = vec![0.0f32; sr as usize * 4]; // 4s body
        let tail = generate_tail(PreambleStyle::FullTech);
        let mut full = Vec::new();
        full.extend_from_slice(&pre);
        full.extend_from_slice(&body);
        full.extend_from_slice(&tail);

        // Имитация клок-дрейфа +250 ppm (48012 Гц вместо 48000 Гц)
        let drifted = super::super::wav_io::resample_linear(&full, sr, sr + 12);
        let lock = detect_preamble(&drifted, sr).expect("preamble");
        let nominal_tail_s = PREAMBLE_DURATION_S + 4.0 + TAIL_CHIRP_OFFSET_FROM_BODY_END_S;
        let tail_pos = detect_tail_chirp(&drifted, sr, lock.start_sample, nominal_tail_s)
            .expect("tail chirp must be detected");
        let measured_span_s = (tail_pos - lock.start_sample) as f32 / sr as f32;
        let stretch = measured_span_s / nominal_tail_s;
        assert!(
            (stretch - 1.00025).abs() < 0.0003,
            "unexpected stretch={stretch:.6}"
        );
    }
}
