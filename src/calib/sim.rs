//! Безпотоковый быстрый симулятор DSP-тракта `bitbybeat` (`HOP_SIZE = 256`, `FFT_SIZE = 1024`).
//!
//! Два уровня работы:
//! 1. `extract_hop_features` — 1 раз прогоняет `BandBank` + `Spectrum` по 30-сек записи (~5600 хопов).
//! 2. `simulate_detectors` — прогоняет `Controller` + 3 `BeatDetector` по готовым фичам за ~10 мкс!

use super::manifest::ReferenceProfile;
use crate::config::{BandCfg, Config, DetectorCfg, DetectorMode};
use crate::control::Controller;
use crate::detect::BeatDetector;
use crate::dsp::{rms_power, BandBank, SmoothFilter, Spectrum};
use crate::neural::NeuralTcnAnalyzer;
use crate::onset::{MedianParams, MedianPeakDetector, SuperFluxAnalyzer};

pub const SIM_HOP_SIZE: usize = 256;
pub const SIM_FFT_SIZE: usize = 1024;
const MAX_COMP_GAIN: f32 = 64.0;

/// Предвычисленные фичи одного хопа (`256` сэмплов) при фиксированных `cutoff_hz`/фильтрах и `input_gain`.
#[derive(Clone, Copy, Debug)]
pub struct HopFeature {
    /// Время центра хопа от начала буфера (сек).
    pub t_s: f32,
    /// `input_rms` (после компрессора и `input_gain`).
    pub input_rms: f32,
    /// Сырые RMS трёх полос *ДО* `pregain`, `threshold`, `gain`, `smooth`.
    pub band_raw_rms: [f32; 3],
    /// `centroid_bins` из FFT 1024.
    pub centroid_bins: f32,
    /// Суммарная энергия спектра.
    pub energy: f32,
    /// Нормализованный `flux_norm` (0..1) как в `engine.rs`.
    pub flux_norm: f32,
    /// Сырые транзиентные ODF из `SuperFluxAnalyzer` (FFT 2048).
    pub sf_kick: f32,
    pub sf_snare: f32,
    pub sf_rythm: f32,
    /// Вероятности каузальной нейросети `NeuralTcnAnalyzer` (0..1).
    pub nn_kick: f32,
    pub nn_snare: f32,
    pub nn_rythm: f32,
}

/// Результат симуляции детекторов по всему буферу: времена фронтов `0 -> 1` (в секундах).
#[derive(Clone, Debug, Default)]
pub struct SimDetections {
    pub kick_times: Vec<f32>,
    pub snare_times: Vec<f32>,
    pub rythm_times: Vec<f32>,
}

fn apply_compressor_inplace(frame: &mut [f32], cfg: &crate::config::CompressorCfg) {
    let thr = 10f32.powf(cfg.threshold_db / 20.0);
    let makeup = 10f32.powf(cfg.makeup_db / 20.0);
    let ratio = cfg.ratio.max(1e-3);
    let exponent = 1.0 / ratio - 1.0;
    for s in frame.iter_mut() {
        let a = s.abs();
        if a > thr {
            let over = a / thr;
            let comp = over.powf(exponent).clamp(1.0 / MAX_COMP_GAIN, MAX_COMP_GAIN);
            *s *= comp;
        }
        *s *= makeup;
    }
}

/// Прогнать моно-буфер через пре-обработку + фильтры полос + FFT и получить компактный массив `HopFeature`.
///
/// `band_raw_rms` сохраняется *до* умножения на `pregain`, чтобы оптимизатор мог мгновенно
/// менять `pregain` без пересчёта биквадов!
pub fn extract_hop_features(mono: &[f32], sr: f32, cfg: &Config) -> Vec<HopFeature> {
    let n_hops = mono.len() / SIM_HOP_SIZE;
    let hop_dt = SIM_HOP_SIZE as f32 / sr.max(1.0);
    let peak_decay = (-hop_dt / 3.0).exp();

    // Создаём копию полос с pregain = 1.0, чтобы вытащить чистый RMS каждой полосы.
    let mut unit_bands: Vec<BandCfg> = cfg.bands.iter().take(3).cloned().collect();
    for b in &mut unit_bands {
        b.pregain = 1.0;
        b.threshold = 0.0;
        b.gain = 1.0;
        b.add = 0.0;
        b.smooth_s = 0.0;
    }

    let mut bank = BandBank::new(&unit_bands, sr);
    let mut spectrum = Spectrum::new(SIM_FFT_SIZE);
    let mut superflux = SuperFluxAnalyzer::new(sr);
    let mut neural = NeuralTcnAnalyzer::new(sr);
    let mut flux_peak = 1e-6f32;
    let mut hop_buf = [0.0f32; SIM_HOP_SIZE];
    let mut out = Vec::with_capacity(n_hops);

    for h in 0..n_hops {
        let start = h * SIM_HOP_SIZE;
        hop_buf.copy_from_slice(&mono[start..start + SIM_HOP_SIZE]);

        if cfg.compressor.enabled {
            apply_compressor_inplace(&mut hop_buf, &cfg.compressor.cfg);
        }
        for s in &mut hop_buf {
            *s = cfg.input_gain.apply(*s);
        }
        let in_rms = rms_power(&hop_buf);

        let (raw_brms, _) = bank.process_frame(&hop_buf, &unit_bands, [1.0; 3], false, hop_dt);
        spectrum.push_block(&hop_buf);
        let sf = superflux.process_hop_ex(
            &hop_buf,
            cfg.detection.kick_hi_hz,
            cfg.detection.hpss_whitening,
        );
        let nn = neural.process_hop(&hop_buf);

        flux_peak = (flux_peak * peak_decay).max(spectrum.flux).max(1e-6);
        let flux_norm = (spectrum.flux / flux_peak).clamp(0.0, 1.0);

        out.push(HopFeature {
            t_s: (start as f32 + 0.5 * SIM_HOP_SIZE as f32) / sr.max(1.0),
            input_rms: in_rms,
            band_raw_rms: raw_brms,
            centroid_bins: spectrum.centroid_bins,
            energy: spectrum.energy,
            flux_norm,
            sf_kick: sf.kick_odf,
            sf_snare: sf.snare_odf,
            sf_rythm: sf.rythm_odf,
            nn_kick: nn.kick,
            nn_snare: nn.snare,
            nn_rythm: nn.rythm,
        });
    }
    out
}

/// Быстрая симуляция детекторов (идентично `engine.rs`: ClassicRms или TransientSuperFlux + Silence Gate).
pub fn simulate_detectors(features: &[HopFeature], sr: f32, cfg: &Config) -> SimDetections {
    let hop_dt = SIM_HOP_SIZE as f32 / sr.max(1.0);
    let mut ctl = Controller::default();
    let mut kick_det = BeatDetector::default();
    let mut snare_det = BeatDetector::default();
    let mut rythm_det = BeatDetector::default();
    let mut sf_kick = MedianPeakDetector::default();
    let mut sf_snare = MedianPeakDetector::default();
    let mut sf_rythm = MedianPeakDetector::default();

    let silence_lin = if cfg.detection.silence_gate_enabled {
        10f32.powf(cfg.detection.silence_gate_db.clamp(-90.0, -10.0) / 20.0)
    } else {
        0.0
    };

    let mut kd = cfg.detectors.first().cloned().unwrap_or_else(|| DetectorCfg {
        name: "kick".into(),
        threshold: 0.3,
        retrigger_s: 0.08,
        active: true,
        hysteresis_enabled: false,
        hysteresis: 0.02,
        trigger_hold_enabled: false,
        trigger_hold_s: 0.05,
    });
    let mut sd = cfg.detectors.get(1).cloned().unwrap_or_else(|| DetectorCfg {
        name: "snare".into(),
        threshold: 0.3,
        retrigger_s: 0.08,
        active: true,
        hysteresis_enabled: false,
        hysteresis: 0.02,
        trigger_hold_enabled: false,
        trigger_hold_s: 0.05,
    });
    let rd = cfg.detectors.get(2).cloned().unwrap_or_else(|| DetectorCfg {
        name: "rythm".into(),
        threshold: 0.45,
        retrigger_s: 0.10,
        active: true,
        hysteresis_enabled: false,
        hysteresis: 0.02,
        trigger_hold_enabled: false,
        trigger_hold_s: 0.05,
    });

    kd.trigger_hold_enabled = false;
    sd.trigger_hold_enabled = false;
    let mut rd_eval = rd;
    rd_eval.trigger_hold_enabled = false;

    let low_pre = cfg.bands.first().map(|b| b.pregain).unwrap_or(1.0);
    let high_pre = cfg.bands.get(2).map(|b| b.pregain).unwrap_or(4.0);

    let mut out = SimDetections::default();
    let mut silence_timer_s = 0.0f32;
    for f in features {
        let silenced = if cfg.detection.silence_gate_enabled && f.input_rms < silence_lin {
            silence_timer_s += hop_dt;
            silence_timer_s >= 0.15
        } else {
            silence_timer_s = 0.0;
            false
        };
        let c = ctl.step(f.input_rms, &cfg.control, hop_dt);
        if cfg.control.enabled {
            kd.threshold = c.kick_thresh;
            sd.threshold = c.snare_thresh;
        }
        let (k, s, r) = match cfg.detection.mode {
            DetectorMode::ClassicRms => {
                let kv = if silenced { 0.0 } else { f.band_raw_rms[0] * low_pre };
                let sv = if silenced { 0.0 } else { f.band_raw_rms[2] * high_pre };
                let rv = if silenced { 0.0 } else { f.flux_norm };
                (
                    kick_det.process(kv, &kd, hop_dt),
                    snare_det.process(sv, &sd, hop_dt),
                    rythm_det.process(rv, &rd_eval, hop_dt),
                )
            }
            DetectorMode::TransientSuperFlux => {
                let win = cfg.detection.median_window_s;
                (
                    sf_kick.process(
                        f.sf_kick,
                        MedianParams {
                            alpha: cfg.detection.kick_alpha,
                            floor: cfg.detection.kick_floor,
                            window_s: win,
                        },
                        &kd,
                        hop_dt,
                        silenced,
                    ),
                    sf_snare.process(
                        f.sf_snare,
                        MedianParams {
                            alpha: cfg.detection.snare_alpha,
                            floor: cfg.detection.snare_floor,
                            window_s: win,
                        },
                        &sd,
                        hop_dt,
                        silenced,
                    ),
                    sf_rythm.process(
                        f.sf_rythm,
                        MedianParams {
                            alpha: cfg.detection.rythm_alpha,
                            floor: cfg.detection.rythm_floor,
                            window_s: win,
                        },
                        &rd_eval,
                        hop_dt,
                        silenced,
                    ),
                )
            }
            DetectorMode::NeuralTcn => {
                let mut n_kd = kd.clone();
                let mut n_sd = sd.clone();
                let mut n_rd = rd_eval.clone();
                for (det, thr) in [
                    (&mut n_kd, cfg.detection.neural_thresh[0]),
                    (&mut n_sd, cfg.detection.neural_thresh[1]),
                    (&mut n_rd, cfg.detection.neural_thresh[2]),
                ] {
                    let t = thr.clamp(0.10, 0.95);
                    det.threshold = t;
                    det.hysteresis_enabled = true;
                    det.hysteresis = (t * 0.25).min(0.08);
                }
                (
                    kick_det.process(if silenced { 0.0 } else { f.nn_kick }, &n_kd, hop_dt),
                    snare_det.process(if silenced { 0.0 } else { f.nn_snare }, &n_sd, hop_dt),
                    rythm_det.process(if silenced { 0.0 } else { f.nn_rythm }, &n_rd, hop_dt),
                )
            }
        };

        if k.1 > 0.5 {
            out.kick_times.push(f.t_s);
        }
        if s.1 > 0.5 {
            out.snare_times.push(f.t_s);
        }
        if r.1 > 0.5 {
            out.rythm_times.push(f.t_s);
        }
    }
    out
}

/// Вычислить перцентиль `p` (`0.0..=1.0`) по срезу чисел.
pub fn percentile(vals: &[f32], p: f32) -> f32 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut sorted = vals.to_vec();
    sorted.sort_by(f32::total_cmp);
    let idx = ((sorted.len() - 1) as f32 * p.clamp(0.0, 1.0)).round() as usize;
    sorted[idx]
}

/// Посчитать `fms` и `sms` сглаженные энергии по хопам (для калибровки `cfg.spectral`).
pub fn compute_smoothed_energies(
    features: &[HopFeature],
    sr: f32,
    fms_smooth_s: f32,
    sms_smooth_s: f32,
) -> (Vec<f32>, Vec<f32>) {
    let hop_dt = SIM_HOP_SIZE as f32 / sr.max(1.0);
    let mut fms_f = SmoothFilter::default();
    let mut sms_f = SmoothFilter::default();
    let mut fms_v = Vec::with_capacity(features.len());
    let mut sms_v = Vec::with_capacity(features.len());
    for f in features {
        fms_v.push(fms_f.process(f.energy, fms_smooth_s, hop_dt));
        sms_v.push(sms_f.process(f.energy, sms_smooth_s, hop_dt));
    }
    (fms_v, sms_v)
}

/// Снять компактный эталонный профиль чистого цифрового тела трека (шаг 50 мс) для `.cal.ron`.
pub fn compute_reference_profile(body_mono: &[f32], sr: u32) -> ReferenceProfile {
    let mut base_cfg = Config::default();
    base_cfg.compressor.enabled = false;
    base_cfg.input_gain.preoff = 0.0;
    base_cfg.input_gain.gain = 1.0;
    base_cfg.input_gain.postoff = 0.0;

    let feats = extract_hop_features(body_mono, sr as f32, &base_cfg);
    if feats.is_empty() {
        return ReferenceProfile::default();
    }

    let step_s = 0.05f32;
    let hops_per_step = ((step_s * sr as f32) / SIM_HOP_SIZE as f32).round().max(1.0) as usize;

    let mut rms = Vec::new();
    let mut low_rms = Vec::new();
    let mut mid_rms = Vec::new();
    let mut high_rms = Vec::new();
    let mut all_rms = Vec::with_capacity(feats.len());
    let mut centroids = Vec::with_capacity(feats.len());
    let mut energies = Vec::with_capacity(feats.len());

    for f in &feats {
        all_rms.push(f.input_rms);
        if f.input_rms > 0.005 {
            centroids.push(f.centroid_bins);
            energies.push(f.energy);
        }
    }

    for chunk in feats.chunks(hops_per_step) {
        let n = chunk.len() as f32;
        rms.push(chunk.iter().map(|f| f.input_rms).sum::<f32>() / n);
        low_rms.push(chunk.iter().map(|f| f.band_raw_rms[0]).sum::<f32>() / n);
        mid_rms.push(chunk.iter().map(|f| f.band_raw_rms[1]).sum::<f32>() / n);
        high_rms.push(chunk.iter().map(|f| f.band_raw_rms[2]).sum::<f32>() / n);
    }

    let p50 = percentile(&all_rms, 0.50).max(1e-4);
    let p95 = percentile(&all_rms, 0.95);
    ReferenceProfile {
        step_s,
        rms,
        low_rms,
        mid_rms,
        high_rms,
        centroid_p10_p90: (percentile(&centroids, 0.10), percentile(&centroids, 0.90)),
        energy_p10_p90: (percentile(&energies, 0.10), percentile(&energies, 0.90)),
        crest_ratio: (p95 / p50).clamp(1.0, 10.0),
    }
}
