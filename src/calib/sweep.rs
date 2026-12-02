//! Логарифмический синус-свип Фарины (снятие АЧХ, f_low_knee, RT20 зала, THD и детекция AGC ОС).

use realfft::RealFftPlanner;
use std::f32::consts::PI;

pub const SILENCE_MEAS_START_S: f32 = 0.90;
pub const SILENCE_MEAS_END_S: f32 = 1.65;
pub const SWEEP_START_S: f32 = 1.70;
pub const SWEEP_DUR_S: f32 = 1.70;
pub const SWEEP_F0: f32 = 28.0;
pub const SWEEP_F1: f32 = 18_000.0;

/// Диагностический паспорт тракта площадки, снятый по преамбуле и телу трека.
#[derive(Clone, Debug, Default)]
pub struct ChainDiagnostics {
    /// Пик сигнала на входе (dBFS).
    pub peak_dbfs: f32,
    pub clipping_detected: bool,
    /// RMS шума на участке тишины (0.9..1.65 с).
    pub noise_rms_raw: f32,
    /// Отношение сигнал/шум (дБ).
    pub snr_db: f32,
    /// Точки АЧХ `(freq_hz, rel_db)` относительно референса 300..1500 Гц (для графика в GUI).
    pub freq_response_db: Vec<(f32, f32)>,
    /// Нижняя граничная частота тракта (-12 дБ от середины): ловит HPF пульта или срез микрофона ноута.
    pub f_low_knee_hz: f32,
    /// Оценка завала ВЧ на 4..10 кГц относительно середины (дБ).
    pub high_tilt_db: f32,
    /// Оценка времени затухания реверберации RT20 (сек) — отдельно для НЧ, СЧ и ВЧ.
    pub rt20_low_s: f32,
    pub rt20_mid_s: f32,
    pub rt20_high_s: f32,
    /// Отношение энергии гармоник (до главного пика ИХ) к основному пику.
    pub thd_ratio: f32,
    /// Подозрение на включённый системный шумодав / WebRTC AGC на микрофоне.
    pub agc_suspected: bool,
    /// Сдвиг масштаба времени (clock drift внешнего плеера, 1.0 = идеально).
    pub clock_stretch: f32,
    /// Измеренная задержка круга (если трек запускал сам `bitbybeat`), мс.
    pub roundtrip_latency_ms: Option<f32>,
    /// Найденные каналы (для многоканального XR18) и фазовая корреляция стереопары.
    pub detected_channels: Vec<usize>,
    pub stereo_phase_corr: Option<f32>,
    /// Какой именно вход реально использовался при записи калибровки.
    pub input_used: String,
    /// Человекочитаемые предупреждения (клиппинг, противофаза, AGC, тихий посыл).
    pub warnings: Vec<String>,
}

/// Экспоненциальный синус-свип Фарины от `f0` до `f1`.
pub fn generate_farina_sweep(sr: u32, dur_s: f32, f0: f32, f1: f32, amp: f32) -> Vec<f32> {
    let n = (sr as f32 * dur_s).round() as usize;
    let mut out = Vec::with_capacity(n);
    let ln_r = (f1 / f0).ln();
    let k = dur_s / ln_r;
    let fade_n = (sr as f32 * 0.015).round() as usize;
    for i in 0..n {
        let t = i as f32 / sr as f32;
        let phase = 2.0 * PI * f0 * k * ((t / k).exp() - 1.0);
        let mut w = 1.0f32;
        if i < fade_n {
            w = 0.5 * (1.0 - (PI * i as f32 / fade_n as f32).cos());
        } else if i + fade_n > n {
            let rem = n - 1 - i;
            w = 0.5 * (1.0 - (PI * rem as f32 / fade_n as f32).cos());
        }
        out.push(phase.sin() * w * amp);
    }
    out
}

/// Музыкальный фильтр-райзер на розовом шуме для режима `StealthClub` (1.7 с).
pub fn generate_stealth_riser(sr: u32, dur_s: f32, amp: f32) -> Vec<f32> {
    let n = (sr as f32 * dur_s).round() as usize;
    let mut out = Vec::with_capacity(n);
    // Простой фильтр розового шума Пола Келлетта + плавный подъём огибающей
    let mut b0 = 0.0f32;
    let mut b1 = 0.0f32;
    let mut b2 = 0.0f32;
    let mut rng: u32 = 0x51A7_BEEF;
    for i in 0..n {
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        let white = ((rng >> 16) as f32 / 32768.0) - 1.0;
        b0 = 0.99765 * b0 + white * 0.0990460;
        b1 = 0.96300 * b1 + white * 0.2965164;
        b2 = 0.57000 * b2 + white * 1.0526913;
        let pink = (b0 + b1 + b2 + white * 0.1848) * 0.12;
        let frac = i as f32 / n.max(1) as f32;
        let env = (frac.powf(0.6)) * if frac > 0.95 { (1.0 - frac) / 0.05 } else { 1.0 };
        out.push(pink * env * amp);
    }
    out
}

/// Инверсный фильтр Фарины: обращённый свип с экспоненциальной компенсацией -6 дБ/октава.
fn farina_inverse_filter(sr: u32, dur_s: f32, f0: f32, f1: f32) -> Vec<f32> {
    let fwd = generate_farina_sweep(sr, dur_s, f0, f1, 1.0);
    let n = fwd.len();
    let ln_r = (f1 / f0).ln();
    let mut inv = vec![0.0f32; n];
    for i in 0..n {
        let t_rev = i as f32 / sr as f32;
        // Мгновенная частота уменьшается экспоненциально от f1 к f0 -> весим пропорционально f(t)/f1
        let weight = (-t_rev * ln_r / dur_s).exp();
        inv[i] = fwd[n - 1 - i] * weight;
    }
    // Нормируем энергию
    let norm = inv.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-9);
    for v in &mut inv {
        *v /= norm;
    }
    inv
}

/// Рассчитать импульсный отклик `h(t)` из записанного участка свипа через FFT-свёртку.
fn deconvolve_ir(recorded_sweep: &[f32], inv_filter: &[f32]) -> Vec<f32> {
    let total = recorded_sweep.len() + inv_filter.len();
    let nfft = total.next_power_of_two();
    let mut planner = RealFftPlanner::<f32>::new();
    let r2c = planner.plan_fft_forward(nfft);
    let c2r = planner.plan_fft_inverse(nfft);

    let mut a = vec![0.0f32; nfft];
    a[..recorded_sweep.len()].copy_from_slice(recorded_sweep);
    let mut b = vec![0.0f32; nfft];
    b[..inv_filter.len()].copy_from_slice(inv_filter);

    let mut sa = r2c.make_output_vec();
    let mut sb = r2c.make_output_vec();
    let _ = r2c.process(&mut a, &mut sa);
    let _ = r2c.process(&mut b, &mut sb);

    for (x, y) in sa.iter_mut().zip(&sb) {
        *x *= *y;
    }
    let mut ir = vec![0.0f32; nfft];
    let _ = c2r.process(&mut sa, &mut ir);
    let scale = 1.0 / nfft as f32;
    for v in &mut ir {
        *v *= scale;
    }
    ir
}

/// Оценить RT20 (в секундах) по импульсному отклику после фильтрации заданным биквад-каскадом.
fn estimate_rt20_from_ir(ir_tail: &[f32], sr: f32) -> f32 {
    if ir_tail.len() < 64 {
        return 0.05;
    }
    // Энергия в блоках по 10 мс
    let blk = (sr * 0.010).round() as usize;
    let n_blks = ir_tail.len() / blk;
    if n_blks < 4 {
        return 0.05;
    }
    let mut energies = Vec::with_capacity(n_blks);
    for b in 0..n_blks {
        let e: f32 = ir_tail[b * blk..(b + 1) * blk]
            .iter()
            .map(|v| v * v)
            .sum::<f32>()
            / blk as f32;
        energies.push(e);
    }
    // Обратное интегрирование Шрёдера (за вычетом шумового хвоста по последним 25%)
    let tail_start = (n_blks * 3) / 4;
    let noise_e = energies[tail_start..].iter().sum::<f32>() / (n_blks - tail_start).max(1) as f32;
    let mut schroeder = vec![0.0f32; n_blks];
    let mut acc = 0.0f32;
    for b in (0..n_blks).rev() {
        acc += (energies[b] - noise_e * 1.1).max(0.0);
        schroeder[b] = acc;
    }
    let e0 = schroeder[0].max(1e-12);
    // Ищем время спада с -5 дБ до -25 дБ (RT20 -> экстраполируем до RT60 * 3, но возвращаем RT20)
    let mut t_m5 = 0.0f32;
    let mut t_m25 = 0.0f32;
    let mut found_m5 = false;
    for (b, &e) in schroeder.iter().enumerate() {
        let db = 10.0 * (e / e0).max(1e-12).log10();
        let t = b as f32 * 0.010;
        if !found_m5 && db <= -5.0 {
            t_m5 = t;
            found_m5 = true;
        }
        if db <= -25.0 {
            t_m25 = t;
            break;
        }
        t_m25 = t;
    }
    (t_m25 - t_m5).clamp(0.03, 1.5)
}

/// Проанализировать захваченную преамбулу (начиная с `start_sample`) и снять паспорт тракта.
pub fn analyze_preamble(captured: &[f32], sr: u32, start_sample: usize) -> ChainDiagnostics {
    let mut diag = ChainDiagnostics {
        f_low_knee_hz: 40.0,
        rt20_low_s: 0.06,
        rt20_mid_s: 0.05,
        rt20_high_s: 0.04,
        clock_stretch: 1.0,
        ..Default::default()
    };
    let srf = sr as f32;

    // 1. Общий пик всей записи
    let peak = captured.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
    diag.peak_dbfs = 20.0 * peak.max(1e-6).log10();
    diag.clipping_detected = peak >= 0.985;
    if diag.clipping_detected {
        diag.warnings.push(
            "Обнаружен клиппинг на входе (пик >= -0.1 dBFS) — прибери посыл с пульта или входной гейн!"
                .into(),
        );
    }

    // 2. Шумовой пол по участку тишины (0.90..1.65 с)
    let s0 = (start_sample + (SILENCE_MEAS_START_S * srf) as usize).min(captured.len());
    let s1 = (start_sample + (SILENCE_MEAS_END_S * srf) as usize).min(captured.len());
    if s1 > s0 + 64 {
        diag.noise_rms_raw = crate::dsp::rms_power(&captured[s0..s1]);
    }

    // 3. Разбор свипа Фарины (1.70..3.95 с, включая 0.55 с хвоста зала)
    let sw0 = (start_sample + (SWEEP_START_S * srf) as usize).min(captured.len());
    let sw_end = (start_sample + ((SWEEP_START_S + SWEEP_DUR_S + 0.55) * srf) as usize)
        .min(captured.len());
    if sw_end <= sw0 + (sr as usize / 2) {
        return diag;
    }
    let sw_slice = &captured[sw0..sw_end];
    let sw_rms = crate::dsp::rms_power(sw_slice);
    diag.snr_db = 20.0 * (sw_rms / diag.noise_rms_raw.max(1e-6)).max(1e-3).log10();

    // Проверка на системный шумодав / WebRTC AGC ОС:
    // на ровном лог-свипе RMS в 4 четвертях (исключая самый крайний низ < 80 Гц) не должен
    // проваливаться резко более чем на 12 дБ между 2-й и 4-й четвертями при нормальном верхе.
    let pure_sw_len = ((SWEEP_DUR_S * srf) as usize).min(sw_slice.len());
    let q = pure_sw_len / 4;
    if q > 256 {
        let rms_q2 = crate::dsp::rms_power(&sw_slice[q..2 * q]);
        let rms_q3 = crate::dsp::rms_power(&sw_slice[2 * q..3 * q]);
        let rms_q4 = crate::dsp::rms_power(&sw_slice[3 * q..4 * q]);
        // Проверяем резкий ступенчатый «обвал» в середине-конце свипа (характерно для шумодава ОС)
        if rms_q2 > 1e-3 && rms_q3 < rms_q2 * 0.22 && rms_q4 < rms_q2 * 0.22 {
            diag.agc_suspected = true;
            diag.warnings.push(
                "Подозрение на системный шумодав/AGC микрофона ОС (сигнал свипа схлопнулся посреди прогона). Отключи эффекты микрофона в PipeWire/Windows!"
                    .into(),
            );
        }
    }

    // Деконволюция ИХ
    let inv = farina_inverse_filter(sr, SWEEP_DUR_S, SWEEP_F0, SWEEP_F1);
    let ir = deconvolve_ir(sw_slice, &inv);
    let (peak_idx, &peak_val) = ir
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .unwrap_or((0, &0.0));
    let peak_abs = peak_val.abs().max(1e-9);

    // Оценка THD (2-я и 3-я гармоники в методе Фарины лежат слева от главного пика на Δt = T * ln(2)/ln(f1/f0))
    let ln_r = (SWEEP_F1 / SWEEP_F0).ln();
    let h2_shift = (SWEEP_DUR_S * 2.0f32.ln() / ln_r * srf).round() as usize;
    if peak_idx > h2_shift + 128 {
        let h2_center = peak_idx - h2_shift;
        let h2_lo = h2_center.saturating_sub(128);
        let h2_hi = (h2_center + 128).min(ir.len());
        let h2_peak = ir[h2_lo..h2_hi]
            .iter()
            .map(|v| v.abs())
            .fold(0.0f32, f32::max);
        diag.thd_ratio = (h2_peak / peak_abs).clamp(0.0, 2.0);
        if diag.thd_ratio > 0.15 && !diag.clipping_detected {
            diag.warnings.push(format!(
                "Высокие гармонические искажения ({:.0}%) — на канале пульта возможен перегруз/сатурация.",
                diag.thd_ratio * 100.0
            ));
        }
    }

    // Вырезаем окно основного импульсного отклика: [-5 мс .. +350 мс]
    let ir_pre = (0.005 * srf) as usize;
    let ir_post = (0.350 * srf) as usize;
    let ir_lo = peak_idx.saturating_sub(ir_pre);
    let ir_hi = (peak_idx + ir_post).min(ir.len());
    let ir_win = &ir[ir_lo..ir_hi];

    // АЧХ H(f) по FFT окна ИХ (размер 16384 -> шаг ~2.9 Гц при 48 кГц)
    let fr_nfft = 16384usize;
    let mut planner = RealFftPlanner::<f32>::new();
    let r2c = planner.plan_fft_forward(fr_nfft);
    let mut fr_in = vec![0.0f32; fr_nfft];
    let copy_n = ir_win.len().min(fr_nfft);
    fr_in[..copy_n].copy_from_slice(&ir_win[..copy_n]);
    let mut fr_out = r2c.make_output_vec();
    let _ = r2c.process(&mut fr_in, &mut fr_out);
    let bin_hz = srf / fr_nfft as f32;

    // Референсный уровень в середине 300..1500 Гц
    let b_ref0 = (300.0 / bin_hz).round() as usize;
    let b_ref1 = ((1500.0 / bin_hz).round() as usize).min(fr_out.len() - 1);
    let mut ref_mags: Vec<f32> = fr_out[b_ref0..=b_ref1].iter().map(|c| c.norm()).collect();
    ref_mags.sort_by(f32::total_cmp);
    let ref_mag = ref_mags.get(ref_mags.len() / 2).copied().unwrap_or(1e-6).max(1e-9);

    // 1/3-октавные центры от 35 Гц до 16 кГц
    let centers = [
        35.0f32, 45.0, 56.0, 71.0, 90.0, 112.0, 140.0, 180.0, 224.0, 280.0, 355.0, 450.0, 560.0,
        710.0, 900.0, 1120.0, 1400.0, 1800.0, 2240.0, 2800.0, 3550.0, 4500.0, 5600.0, 7100.0,
        9000.0, 11200.0, 14000.0,
    ];
    let mut high_sum = 0.0f32;
    let mut high_cnt = 0usize;
    for &fc in &centers {
        let f_lo = fc / 1.122;
        let f_hi = fc * 1.122;
        let i0 = ((f_lo / bin_hz).floor() as usize).max(1);
        let i1 = ((f_hi / bin_hz).ceil() as usize).min(fr_out.len() - 1);
        if i1 < i0 {
            continue;
        }
        let rms_mag = (fr_out[i0..=i1]
            .iter()
            .map(|c| c.norm_sqr())
            .sum::<f32>()
            / (i1 - i0 + 1) as f32)
            .sqrt();
        let db = (20.0 * (rms_mag / ref_mag).max(1e-5).log10()).clamp(-48.0, 24.0);
        diag.freq_response_db.push((fc, db));
        if (4000.0..=10_000.0).contains(&fc) {
            high_sum += db;
            high_cnt += 1;
        }
    }
    if high_cnt > 0 {
        diag.high_tilt_db = high_sum / high_cnt as f32;
    }

    // Поиск f_low_knee_hz: идём сверху вниз от 280 Гц до 35 Гц, первая точка ниже -12 дБ
    diag.f_low_knee_hz = 35.0;
    for &(fc, db) in diag.freq_response_db.iter().rev() {
        if fc <= 280.0 && db < -12.0 {
            diag.f_low_knee_hz = fc;
            break;
        }
    }

    // Оценка RT20 по полосам (прогоняем хвост ИХ от пика через 3 полосовых фильтра)
    let tail = &ir[peak_idx..(peak_idx + ir_post).min(ir.len())];
    let mut lp = crate::dsp::BiquadCascade::design(crate::config::FilterKind::LowPass, srf, 200.0, 0.707, 12.0);
    let mut bp = crate::dsp::BiquadCascade::design(crate::config::FilterKind::BandPass, srf, 1000.0, 0.707, 12.0);
    let mut hp = crate::dsp::BiquadCascade::design(crate::config::FilterKind::HighPass, srf, 3500.0, 0.707, 12.0);
    let low_ir: Vec<f32> = tail.iter().map(|&x| lp.process(x)).collect();
    let mid_ir: Vec<f32> = tail.iter().map(|&x| bp.process(x)).collect();
    let high_ir: Vec<f32> = tail.iter().map(|&x| hp.process(x)).collect();
    diag.rt20_low_s = estimate_rt20_from_ir(&low_ir, srf);
    diag.rt20_mid_s = estimate_rt20_from_ir(&mid_ir, srf);
    diag.rt20_high_s = estimate_rt20_from_ir(&high_ir, srf);

    if diag.f_low_knee_hz >= 100.0 {
        diag.warnings.push(format!(
            "Сильный спад НЧ ниже {:.0} Гц (HPF на пульте или капсюль микрофона ноутбука) — фильтр бочки будет адаптирован вверх.",
            diag.f_low_knee_hz
        ));
    }

    diag
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calib::chirp::{generate_preamble, PreambleStyle};
    use crate::calib::manifest::CALIB_SAMPLE_RATE;

    #[test]
    fn farina_sweep_detects_laptop_mic_highpass_rolloff() {
        let sr = CALIB_SAMPLE_RATE;
        let pre = generate_preamble(0x0001, PreambleStyle::FullTech);
        // Имитируем микрофон ноутбука: HPF на 160 Гц (24 дБ/окт)
        let mut hpf = crate::dsp::BiquadCascade::design(
            crate::config::FilterKind::HighPass,
            sr as f32,
            160.0,
            0.707,
            24.0,
        );
        let filtered: Vec<f32> = pre.iter().map(|&x| hpf.process(x)).collect();
        let d = analyze_preamble(&filtered, sr, 0);
        assert!(
            d.f_low_knee_hz >= 100.0 && d.f_low_knee_hz <= 200.0,
            "expected f_low_knee ~112..180Hz, got {}",
            d.f_low_knee_hz
        );
        assert!(!d.agc_suspected);
        assert!(!d.clipping_detected);
    }

    #[test]
    fn flat_line_chain_has_low_knee_near_bottom() {
        let sr = CALIB_SAMPLE_RATE;
        let pre = generate_preamble(0x0001, PreambleStyle::FullTech);
        let d = analyze_preamble(&pre, sr, 0);
        assert!(
            d.f_low_knee_hz <= 50.0,
            "flat chain should have f_low_knee <= 50Hz, got {}",
            d.f_low_knee_hz
        );
    }
}
