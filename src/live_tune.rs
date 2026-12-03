//! Безучительский «Live Auto-Tune» (10 сек) прямо под живой микс с пульта/входа.
//!
//! Захватывает 10 секунд сырого моно-входа через `CalibAudioTap` без прерывания шоу,
//! оценивает рабочий RMS, пики, шумовую полку, плотность ODF и НЧ-центроид бочки,
//! после чего мягко подстраивает `input_gain`, `silence_gate_db`, `kick_hi_hz`
//! и `(alpha, floor)` для `SuperFlux` (а также `pregain` для `ClassicRms`).

use crate::calib::sim::{extract_hop_features, percentile, SIM_HOP_SIZE};
use crate::config::{Config, DetectorCfg, DetectorMode};
use crate::detect::BeatDetector;
use crate::dsp::rms_power;
use crate::onset::{MedianParams, MedianPeakDetector};
use realfft::RealFftPlanner;
use std::f32::consts::PI;

pub const LIVE_TUNE_DURATION_S: f32 = 10.0;

#[derive(Clone, Debug)]
pub struct LiveTuneOutcome {
    pub updated: Option<Config>,
    pub summary: String,
}

fn count_hits(odf: &[f32], alpha: f32, floor: f32, window_s: f32, retrigger_s: f32, hop_dt: f32) -> usize {
    let mut det = MedianPeakDetector::default();
    let dcfg = DetectorCfg {
        name: String::new(),
        threshold: 0.3,
        retrigger_s,
        active: true,
        hysteresis_enabled: false,
        hysteresis: 0.0,
        trigger_hold_enabled: false,
        trigger_hold_s: 0.0,
    };
    let params = MedianParams {
        alpha,
        floor,
        window_s,
    };
    let mut hits = 0usize;
    for &v in odf {
        let (_, tr) = det.process(v, params, &dcfg, hop_dt, false);
        if tr > 0.5 {
            hits += 1;
        }
    }
    hits
}

/// Подобрать `(alpha, floor)` без эталона по распределению ODF и разумной плотности ударов (`target_lo..target_hi` Гц).
fn tune_odf_channel(
    odf: &[f32],
    window_s: f32,
    retrigger_s: f32,
    hop_dt: f32,
    dur_s: f32,
    target_rate_lo: f32,
    target_rate_hi: f32,
) -> (f32, f32) {
    if odf.is_empty() {
        return (2.4, 0.08);
    }
    let p50 = percentile(odf, 0.50).max(1e-4);
    let p97 = percentile(odf, 0.97).max(0.03);
    let crest = (p97 / p50).clamp(1.2, 20.0);

    // На чистых треках с высоким crest мягче (1.8..2.2), на плотной каше строже (2.6..3.6).
    let mut alpha = if crest > 7.0 {
        1.9
    } else if crest > 4.0 {
        2.3
    } else if crest > 2.5 {
        2.8
    } else {
        3.4
    };
    let floor = (p97 * 0.16).clamp(0.015, 0.60);

    for _ in 0..8 {
        let hits = count_hits(odf, alpha, floor, window_s, retrigger_s, hop_dt);
        let rate = hits as f32 / dur_s.max(1.0);
        if rate > target_rate_hi && alpha < 5.2 {
            alpha = (alpha + 0.35).min(5.2);
        } else if rate < target_rate_lo && alpha > 1.3 {
            alpha = (alpha - 0.25).max(1.3);
        } else {
            break;
        }
    }
    (alpha, floor)
}

/// Подобрать порог вероятности `NeuralTcn` (`0.22..0.88`) по целевой плотности срабатываний.
fn tune_neural_channel(
    probs: &[f32],
    retrigger_s: f32,
    hop_dt: f32,
    dur_s: f32,
    target_rate_lo: f32,
    target_rate_hi: f32,
) -> f32 {
    if probs.is_empty() {
        return 0.55;
    }
    let p98 = percentile(probs, 0.98);
    let mut thr = (p98 * 0.62).clamp(0.25, 0.80);
    for _ in 0..8 {
        let mut det = BeatDetector::default();
        let dcfg = DetectorCfg {
            name: String::new(),
            threshold: thr,
            retrigger_s,
            active: true,
            hysteresis_enabled: true,
            hysteresis: (thr * 0.25).min(0.08),
            trigger_hold_enabled: false,
            trigger_hold_s: 0.0,
        };
        let mut hits = 0usize;
        for &p in probs {
            if det.process(p, &dcfg, hop_dt).1 > 0.5 {
                hits += 1;
            }
        }
        let rate = hits as f32 / dur_s.max(1.0);
        if rate > target_rate_hi && thr < 0.88 {
            thr = (thr + 0.06).min(0.88);
        } else if rate < target_rate_lo && thr > 0.22 {
            thr = (thr - 0.05).max(0.22);
        } else {
            break;
        }
    }
    thr
}

/// Оценить преобладающую верхнюю границу бочки (в Гц) на самых энергичных НЧ-хопах.
fn estimate_kick_hi_hz(raw_mono: &[f32], sr: f32, prev_hz: f32) -> f32 {
    const N: usize = 1024;
    if raw_mono.len() < N * 4 {
        return prev_hz;
    }
    let mut planner = RealFftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(N);
    let mut buf_in = vec![0.0f32; N];
    let mut buf_out = fft.make_output_vec();
    let win: Vec<f32> = (0..N)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / N as f32).cos())
        .collect();
    let bin_hz = sr.max(8000.0) / N as f32;
    let b_lo = ((40.0 / bin_hz).round() as usize).max(1);
    let b_hi = ((240.0 / bin_hz).round() as usize).min(N / 2);

    let mut hop_centroids = Vec::new();
    for chunk in raw_mono.chunks_exact(N / 2) {
        if chunk.len() < N / 2 {
            break;
        }
        let r = rms_power(chunk);
        if r < 0.005 {
            continue;
        }
        // Копируем в окно с нулевым дополнением/повтором не нужно: берём полноценные окна N
        let _ = r;
    }
    for win_chunk in raw_mono.chunks_exact(N) {
        for i in 0..N {
            buf_in[i] = win_chunk[i] * win[i];
        }
        if fft.process(&mut buf_in, &mut buf_out).is_err() {
            continue;
        }
        let mut num = 0.0f32;
        let mut den = 0.0f32;
        for (k, c) in buf_out.iter().enumerate().take(b_hi + 1).skip(b_lo) {
            let p = c.norm_sqr();
            num += p * (k as f32 * bin_hz);
            den += p;
        }
        if den > 1e-6 {
            hop_centroids.push((den, num / den));
        }
    }
    if hop_centroids.len() < 4 {
        return prev_hz;
    }
    hop_centroids.sort_by(|a, b| b.0.total_cmp(&a.0));
    let top_n = (hop_centroids.len() / 5).max(3).min(hop_centroids.len());
    let mean_c: f32 = hop_centroids[..top_n].iter().map(|x| x.1).sum::<f32>() / top_n as f32;
    // Верхняя граница kick_hi_hz примерно на +55 Гц выше энергетического центроида бочки
    let target = (mean_c + 55.0).clamp(115.0, 230.0);
    (prev_hz * 0.45 + target * 0.55).clamp(115.0, 230.0)
}

/// Проанализировать записанное живое окно (`raw_mono`) и сформировать безопасный патч `Config`.
pub fn analyze_live_window(raw_mono: &[f32], sr: f32, current_cfg: &Config) -> LiveTuneOutcome {
    let min_samples = (sr * 2.5) as usize;
    if raw_mono.len() < min_samples {
        return LiveTuneOutcome {
            updated: None,
            summary: "недостаточно аудио (<2.5 с) — пропуск".into(),
        };
    }

    let mut hop_rms = Vec::with_capacity(raw_mono.len() / SIM_HOP_SIZE);
    let mut raw_peak = 0.0f32;
    for chunk in raw_mono.chunks_exact(SIM_HOP_SIZE) {
        hop_rms.push(rms_power(chunk));
        for &s in chunk {
            raw_peak = raw_peak.max(s.abs());
        }
    }

    let p75_rms = percentile(&hop_rms, 0.75);
    let p10_rms = percentile(&hop_rms, 0.10);
    if p75_rms < 1e-4 || raw_peak < 5e-4 {
        return LiveTuneOutcome {
            updated: None,
            summary: "тишина на входе — настройки сохранены".into(),
        };
    }

    let mut next = current_cfg.clone();

    // 1. Мягкий Auto-Gain Trim к целевому RMS 0.17 с жёсткой защитой от клиппинга
    let old_gain = current_cfg.input_gain.gain.max(0.05);
    let raw_ratio = (0.17 / p75_rms).clamp(old_gain / 2.5, old_gain * 2.5);
    let clip_cap = (0.88 / raw_peak.max(1e-4)).clamp(0.15, 16.0);
    let new_gain = raw_ratio.min(clip_cap).clamp(0.15, 16.0);
    next.input_gain.gain = new_gain;

    // 2. Считаем фичи с новым входным гейном
    let feats = extract_hop_features(raw_mono, sr, &next);
    let hop_dt = SIM_HOP_SIZE as f32 / sr.max(8000.0);
    let dur_s = feats.len() as f32 * hop_dt;

    // 3. Silence Gate по шумовой полке в паузах
    let scaled_p10 = (p10_rms * new_gain).max(1e-5);
    let scaled_p75 = (p75_rms * new_gain).max(1e-4);
    let gate_lin = if scaled_p10 < scaled_p75 * 0.25 {
        (scaled_p10 * 1.45).min(scaled_p75 * 0.30)
    } else {
        scaled_p75 * 0.08
    };
    next.detection.silence_gate_enabled = true;
    next.detection.silence_gate_db = (20.0 * gate_lin.max(1e-4).log10()).clamp(-72.0, -34.0);

    // 4. Подстройка SuperFlux (kick_hi_hz + alpha/floor)
    next.detection.kick_hi_hz = estimate_kick_hi_hz(raw_mono, sr, current_cfg.detection.kick_hi_hz);
    let k_odf: Vec<f32> = feats.iter().map(|f| f.sf_kick).collect();
    let s_odf: Vec<f32> = feats.iter().map(|f| f.sf_snare).collect();
    let r_odf: Vec<f32> = feats.iter().map(|f| f.sf_rythm).collect();

    let win_s = next.detection.median_window_s;
    let k_rt = next.detectors.first().map(|d| d.retrigger_s).unwrap_or(0.10).max(0.09);
    let s_rt = next.detectors.get(1).map(|d| d.retrigger_s).unwrap_or(0.10).max(0.09);
    let r_rt = next.detectors.get(2).map(|d| d.retrigger_s).unwrap_or(0.08).max(0.08);

    let (ka, kfl) = tune_odf_channel(&k_odf, win_s, k_rt, hop_dt, dur_s, 0.4, 3.6);
    let (sa, sfl) = tune_odf_channel(&s_odf, win_s, s_rt, hop_dt, dur_s, 0.3, 3.4);
    let (ra, rfl) = tune_odf_channel(&r_odf, win_s, r_rt, hop_dt, dur_s, 0.8, 7.5);

    next.detection.kick_alpha = ka;
    next.detection.kick_floor = kfl;
    next.detection.snare_alpha = sa;
    next.detection.snare_floor = sfl;
    next.detection.rythm_alpha = ra;
    next.detection.rythm_floor = rfl;

    // 5. Подстройка порогов вероятности для NeuralTcn
    let nn_k: Vec<f32> = feats.iter().map(|f| f.nn_kick).collect();
    let nn_s: Vec<f32> = feats.iter().map(|f| f.nn_snare).collect();
    let nn_r: Vec<f32> = feats.iter().map(|f| f.nn_rythm).collect();
    let nk_thr = tune_neural_channel(&nn_k, k_rt, hop_dt, dur_s, 0.4, 3.6);
    let ns_thr = tune_neural_channel(&nn_s, s_rt, hop_dt, dur_s, 0.3, 3.4);
    let nr_thr = tune_neural_channel(&nn_r, r_rt, hop_dt, dur_s, 0.8, 7.5);
    next.detection.neural_thresh = [nk_thr, ns_thr, nr_thr];

    // 6. Подстройка pregain полос для ClassicRms (если пользователь в классике)
    let low_p90 = percentile(&feats.iter().map(|f| f.band_raw_rms[0]).collect::<Vec<_>>(), 0.90).max(1e-4);
    let high_p90 = percentile(&feats.iter().map(|f| f.band_raw_rms[2]).collect::<Vec<_>>(), 0.90).max(1e-4);
    if let Some(b0) = next.bands.get_mut(0) {
        b0.pregain = (0.45 / low_p90).clamp(0.4, 8.0);
    }
    if let Some(b2) = next.bands.get_mut(2) {
        b2.pregain = (0.42 / high_p90).clamp(0.5, 12.0);
    }

    let summary = match next.detection.mode {
        DetectorMode::NeuralTcn => format!(
            "gain {:.2}→{:.2}x | gate {:.0} дБ | TCN P={:.2}/{:.2}/{:.2}",
            old_gain, new_gain, next.detection.silence_gate_db, nk_thr, ns_thr, nr_thr
        ),
        _ => format!(
            "gain {:.2}→{:.2}x | gate {:.0} дБ | kick до {:.0} Гц α={:.1} | snare α={:.1}",
            old_gain, new_gain, next.detection.silence_gate_db, next.detection.kick_hi_hz, ka, sa
        ),
    };
    LiveTuneOutcome {
        updated: Some(next),
        summary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_tune_skips_silence_without_mutating_config() {
        let cfg = Config::default();
        let silence = vec![0.0f32; 48_000 * 4];
        let out = analyze_live_window(&silence, 48_000.0, &cfg);
        assert!(out.updated.is_none());
    }

    #[test]
    fn live_tune_boosts_quiet_track_and_avoids_clipping() {
        let sr = 48_000.0f32;
        let total = (sr * 6.0) as usize;
        let mut audio = vec![0.0f32; total];
        // Тихий трек (амплитуда ~0.045) с бочками каждые 0.5 с и снейрами каждые 1.0 с
        for beat in 0..11 {
            let start = ((0.3 + beat as f32 * 0.5) * sr) as usize;
            let mut ph = 0.0f32;
            for i in 0..(0.14 * sr) as usize {
                if start + i >= total {
                    break;
                }
                let t = i as f32 / sr;
                let f = 48.0 + 90.0 * (-t / 0.025).exp();
                ph += 2.0 * PI * f / sr;
                audio[start + i] += ph.sin() * (-t / 0.06).exp() * 0.05;
            }
        }
        let mut cfg = Config::default();
        cfg.input_gain.gain = 1.0;
        let out = analyze_live_window(&audio, sr, &cfg);
        let updated = out.updated.expect("should tune non-silent signal");
        assert!(updated.input_gain.gain > 1.5, "got {}", updated.input_gain.gain);
        let peak = audio.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(peak * updated.input_gain.gain <= 0.90);
        assert!(updated.detection.silence_gate_enabled);
    }
}
