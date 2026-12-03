//! 5-ступенчатый supervised-оптимизатор параметров `Config` под конкретный тракт площадки.

use super::chirp::{detect_preamble, detect_tail_chirp, SyncLock};
use super::manifest::{CalibManifest, SectionRole, TrackEvent, TrapKind, TrapZone};
use super::sim::{
    compute_smoothed_energies, extract_hop_features, percentile, simulate_detectors, HopFeature,
    SIM_HOP_SIZE,
};
use super::sweep::{analyze_preamble, ChainDiagnostics};
use crate::config::{Config, GainCfg, SigmoidCfg};
use crate::control::Controller;
use crate::detect::BeatDetector;
use anyhow::{anyhow, bail, Result};

/// Физический режим калибровки тракта.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalibMode {
    /// Линейный возврат с микшера / звуковой карты (Behringer XR18, AUX/Main L/R, loopback).
    MixerLine,
    /// Автономный режим без проводов: воздух зала + встроенный микрофон ноутбука.
    AcousticMic,
}

/// Оценка качества детекции по одному каналу (`kick`, `snare` или `rythm`).
#[derive(Clone, Debug, Default)]
pub struct ChannelScore {
    pub expected_hits: usize,
    pub tp: f32,
    pub fp: f32,
    pub fn_missed: f32,
    pub double_triggers: usize,
    pub trap_fp: usize,
    pub f_beta: f32,
}

impl ChannelScore {
    pub fn tp_count(&self) -> usize {
        self.tp.round() as usize
    }
    pub fn fp_count(&self) -> usize {
        self.fp.round() as usize
    }
}

/// Полная сводка точности по трём детекторам.
#[derive(Clone, Debug, Default)]
pub struct Scorecard {
    pub kick: ChannelScore,
    pub snare: ChannelScore,
    pub rythm: ChannelScore,
}

/// Итоговый результат калибровки площадки.
#[derive(Clone, Debug)]
pub struct CalibResult {
    pub track_title: String,
    pub track_id: u16,
    pub mode: CalibMode,
    pub sync: SyncLock,
    pub diagnostics: ChainDiagnostics,
    pub before: Scorecard,
    pub after: Scorecard,
    pub calibrated_config: Config,
    pub summary_notes: Vec<String>,
}

/// Сопоставить детектированные времена с эталонными событиями и зонами-ловушками.
///
/// Окно допуска `[-15 мс, +45 мс]` (несимметрично вправо из-за групповой задержки фильтра и RMS).
pub fn evaluate_channel(
    detected: &[f32],
    events: &[TrackEvent],
    traps: &[TrapZone],
    relevant_traps: &[TrapKind],
) -> ChannelScore {
    const WIN_PRE: f32 = 0.018;
    const WIN_POST: f32 = 0.050;
    const BETA: f32 = 0.8;

    let mut used = vec![false; detected.len()];
    let mut tp = 0.0f32;
    let mut fn_missed = 0.0f32;
    let mut double_triggers = 0usize;

    for ev in events {
        let mut hits_in_win = 0usize;
        for (i, &dt) in detected.iter().enumerate() {
            if !used[i] && dt >= ev.t - WIN_PRE && dt <= ev.t + WIN_POST {
                used[i] = true;
                hits_in_win += 1;
            }
        }
        if hits_in_win == 0 {
            fn_missed += ev.weight;
        } else {
            tp += ev.weight;
            if hits_in_win > 1 {
                double_triggers += hits_in_win - 1;
            }
        }
    }

    let mut fp = 0.0f32;
    let mut trap_fp = 0usize;
    for (i, &dt) in detected.iter().enumerate() {
        if used[i] {
            continue;
        }
        let in_trap = traps
            .iter()
            .any(|z| dt >= z.t0 && dt <= z.t1 && relevant_traps.contains(&z.kind));
        if in_trap {
            fp += 3.0;
            trap_fp += 1;
        } else {
            fp += 1.0;
        }
    }

    let b2 = BETA * BETA;
    let denom = (1.0 + b2) * tp + b2 * fn_missed + fp + 2.0 * double_triggers as f32;
    let f_beta = if denom > 1e-6 {
        ((1.0 + b2) * tp / denom).clamp(0.0, 1.0)
    } else if events.is_empty() && fp == 0.0 {
        1.0
    } else {
        0.0
    };

    ChannelScore {
        expected_hits: events.len(),
        tp,
        fp,
        fn_missed,
        double_triggers,
        trap_fp,
        f_beta,
    }
}

fn evaluate_all(
    features: &[HopFeature],
    sr: f32,
    cfg: &Config,
    manifest: &CalibManifest,
    body_start_s: f32,
    stretch: f32,
) -> Scorecard {
    let sim = simulate_detectors(features, sr, cfg);
    let to_body_time = |times: &[f32]| -> Vec<f32> {
        times
            .iter()
            .filter_map(|&t| {
                let rel = (t - body_start_s) / stretch;
                if rel >= -0.05 && rel <= manifest.body_duration_s + 0.05 {
                    Some(rel)
                } else {
                    None
                }
            })
            .collect()
    };

    let kick_rel = to_body_time(&sim.kick_times);
    let snare_rel = to_body_time(&sim.snare_times);
    let rythm_rel = to_body_time(&sim.rythm_times);

    Scorecard {
        kick: evaluate_channel(
            &kick_rel,
            &manifest.kicks,
            &manifest.traps,
            &[
                TrapKind::SustainedSubBass,
                TrapKind::LoudMelodicBreak,
                TrapKind::Silence,
            ],
        ),
        snare: evaluate_channel(
            &snare_rel,
            &manifest.snares,
            &manifest.traps,
            &[
                TrapKind::HiHatRollNoSnare,
                TrapKind::LoudMelodicBreak,
                TrapKind::Silence,
            ],
        ),
        rythm: evaluate_channel(
            &rythm_rel,
            &manifest.rythms,
            &manifest.traps,
            &[TrapKind::Silence],
        ),
    }
}

/// Аналитически перевести пару порогов `(thr_quiet, thr_loud)` при значениях лага `(l_quiet, l_loud)`
/// в прозрачный линейный маппер (`x = lag`) и гладкую сигмоиду `SigmoidCfg`.
fn fit_sigmoid_for_two_points(
    l_quiet: f32,
    thr_quiet: f32,
    l_loud: f32,
    thr_loud: f32,
) -> (GainCfg, SigmoidCfg) {
    let map = GainCfg {
        preoff: 0.0,
        gain: 1.0,
        postoff: 0.0,
        torange: None,
    };
    let t_lo = thr_quiet.max(0.01);
    let t_hi = thr_loud.max(t_lo);

    if (t_hi - t_lo) < 0.015 || (l_loud - l_quiet).abs() < 0.015 {
        // Почти постоянный порог (один уровень громкости) — мягкая почти плоская сигмоида.
        let mid = 0.5 * (t_lo + t_hi);
        let sig = SigmoidCfg {
            enabled: true,
            ceil: (mid * 2.0).clamp(0.05, 4.0),
            k: 0.25,
            center: 0.5 * (l_quiet + l_loud),
            asymmetric: false,
            k_left: 0.25,
            k_right: 0.25,
        };
        return (map, sig);
    }

    let ceil = (t_hi * 1.35).clamp(0.10, 4.0);
    let p_lo = (t_lo / ceil).clamp(0.06, 0.88);
    let p_hi = (t_hi / ceil).clamp(p_lo + 0.04, 0.94);
    let logit = |p: f32| (p / (1.0 - p)).ln();
    let k = ((logit(p_hi) - logit(p_lo)) / (l_loud - l_quiet).max(0.015)).clamp(0.5, 28.0);
    let center = (l_quiet - logit(p_lo) / k).clamp(-2.0, 4.0);

    let sig = SigmoidCfg {
        enabled: true,
        ceil,
        k,
        center,
        asymmetric: false,
        k_left: k,
        k_right: k,
    };
    (map, sig)
}

#[derive(Clone, Copy)]
struct SingleDetParams {
    retrigger_s: f32,
    hyst_on: bool,
    hyst: f32,
    hop_dt: f32,
    body_dur_s: f32,
}

/// Прогнать одиночный детектор по массиву значений `vals[h]` с адаптивными (или ручными) порогами `thrs[h]`.
fn sim_single_detector(
    vals: &[f32],
    thrs: &[f32],
    times_rel: &[f32],
    p: SingleDetParams,
) -> Vec<f32> {
    let mut det = BeatDetector::default();
    let mut dcfg = crate::config::DetectorCfg {
        name: String::new(),
        threshold: 0.3,
        retrigger_s: p.retrigger_s,
        active: true,
        hysteresis_enabled: p.hyst_on,
        hysteresis: p.hyst,
        trigger_hold_enabled: false,
        trigger_hold_s: 0.0,
    };
    let mut hits = Vec::new();
    for i in 0..vals.len() {
        dcfg.threshold = thrs[i];
        let (_, trig) = det.process(vals[i], &dcfg, p.hop_dt);
        if trig > 0.5 {
            let t = times_rel[i];
            if t >= -0.05 && t <= p.body_dur_s + 0.05 {
                hits.push(t);
            }
        }
    }
    hits
}

/// Измерить контраст полосы (средний пик в окнах событий / медиана вне событий) для выбора `cutoff_hz`.
fn band_event_contrast(
    features: &[HopFeature],
    band_idx: usize,
    events: &[TrackEvent],
    body_start_s: f32,
    stretch: f32,
    body_dur_s: f32,
) -> f32 {
    if events.is_empty() {
        return 0.0;
    }
    let mut hit_peaks = Vec::with_capacity(events.len());
    let mut bg = Vec::new();
    for f in features {
        let rel = (f.t_s - body_start_s) / stretch;
        if rel < 0.0 || rel > body_dur_s {
            continue;
        }
        let near = events.iter().any(|e| rel >= e.t - 0.02 && rel <= e.t + 0.06);
        if !near {
            bg.push(f.band_raw_rms[band_idx]);
        }
    }
    for e in events {
        let mut pk = 0.0f32;
        for f in features {
            let rel = (f.t_s - body_start_s) / stretch;
            if rel >= e.t - 0.015 && rel <= e.t + 0.055 {
                pk = pk.max(f.band_raw_rms[band_idx]);
            }
        }
        hit_peaks.push(pk);
    }
    let hit_med = percentile(&hit_peaks, 0.50);
    let bg_med = percentile(&bg, 0.50).max(1e-5);
    hit_med / bg_med
}

/// Главная точка входа оптимизатора: принимает записанный моно-буфер с пульта/микрофона,
/// находит преамбулу (или использует переданный `forced_manifest`), и выдаёт готовый `Config`.
pub fn calibrate_from_recording(
    captured_mono: &[f32],
    sr: u32,
    base_cfg: &Config,
    mode: CalibMode,
    forced_manifest: Option<&CalibManifest>,
    tracks_dir: &std::path::Path,
) -> Result<CalibResult> {
    if captured_mono.len() < sr as usize * 5 {
        bail!("запись слишком короткая (< 5 сек) — калибровка невозможна");
    }

    // ── Стадия 0: синхронизация по чирпу + разбор преамбулы ──
    let sync = detect_preamble(captured_mono, sr)
        .ok_or_else(|| anyhow!("стартовый синхро-чирп не обнаружен на входе (проверь уровень сигнала и маршрут)"))?;

    let manifest_owned: CalibManifest;
    let manifest: &CalibManifest = if let Some(m) = forced_manifest {
        m
    } else {
        if !sync.crc_ok {
            bail!(
                "чирп найден, но CRC4 ID трека не сошёлся (id={:#06x}, слишком сильный шум/искажения)",
                sync.track_id
            );
        }
        let entry = super::manifest::find_track_by_id(tracks_dir, sync.track_id).ok_or_else(|| {
            anyhow!(
                "распознан track_id={:#06x}, но его манифест .cal.ron не найден в {}",
                sync.track_id,
                tracks_dir.display()
            )
        })?;
        manifest_owned = entry.manifest;
        &manifest_owned
    };

    let mut diag = analyze_preamble(captured_mono, sr, sync.start_sample);

    // Проверка хвостового чирпа для точной компенсации clock drift внешнего плеера
    let stretch = if let Some(tail_pos) = detect_tail_chirp(
        captured_mono,
        sr,
        sync.start_sample,
        manifest.tail_chirp_offset_s,
    ) {
        let measured_span_s = (tail_pos - sync.start_sample) as f32 / sr as f32;
        let ratio = measured_span_s / manifest.tail_chirp_offset_s.max(1.0);
        if (0.985..=1.015).contains(&ratio) {
            ratio
        } else {
            1.0
        }
    } else {
        1.0
    };
    diag.clock_stretch = stretch;

    let srf = sr as f32;
    let body_start_s = sync.start_sample as f32 / srf + manifest.preamble_body_offset_s * stretch;
    let body_i0 = ((body_start_s * srf).round() as usize).min(captured_mono.len());
    let body_i1 = (((body_start_s + manifest.body_duration_s * stretch) * srf).round() as usize)
        .min(captured_mono.len());
    if body_i1 <= body_i0 + sr as usize {
        bail!("в записи отсутствует музыкальное тело трека после преамбулы");
    }

    // Оценка «ДО калибровки» на исходном конфиге
    let before_feats = extract_hop_features(captured_mono, srf, base_cfg);
    let before_score = evaluate_all(&before_feats, srf, base_cfg, manifest, body_start_s, stretch);

    let mut cfg = base_cfg.clone();
    let mut notes: Vec<String> = Vec::new();

    // ── Стадия 1: входной уровень (`input_gain`) и компрессор ──
    let captured_body_rms = crate::dsp::rms_power(&captured_mono[body_i0..body_i1]);
    if captured_body_rms < 1e-4 {
        bail!("на участке музыкального трека полная тишина (RMS={captured_body_rms:.5}) — проверь посыл на пульте");
    }
    if captured_body_rms < diag.noise_rms_raw * 1.8 && diag.noise_rms_raw > 1e-4 {
        diag.warnings.push(format!(
            "Очень низкий сигнал относительно шума (SNR {:.1} дБ) — точность может быть снижена.",
            diag.snr_db
        ));
    }

    let ref_body_rms = if !manifest.ref_profile.rms.is_empty() {
        let sum_sq: f32 = manifest.ref_profile.rms.iter().map(|v| v * v).sum();
        (sum_sq / manifest.ref_profile.rms.len() as f32).sqrt().max(0.05)
    } else {
        0.18
    };

    // Снимаем потенциальный дефолтный TD-экспандер (ratio < 1), если он был включён.
    if cfg.compressor.enabled && cfg.compressor.cfg.ratio < 1.0 {
        cfg.compressor.enabled = false;
        notes.push("Отключён экспандер в компрессоре (ratio < 1) для стабильной калибровки.".into());
    }
    let gain = (ref_body_rms / captured_body_rms).clamp(0.15, 12.0);
    cfg.input_gain = GainCfg {
        preoff: 0.0,
        gain,
        postoff: 0.0,
        torange: None,
    };
    notes.push(format!(
        "input_gain = {gain:.2}x (приход RMS {captured_body_rms:.4} -> эталон {ref_body_rms:.3})"
    ));

    // ── Стадия 2: адаптация `cutoff_hz` (под микрофон ноута / HPF пульта / хэты) и `bands[i].pregain` ──
    let need_low_shift = mode == CalibMode::AcousticMic || diag.f_low_knee_hz >= 95.0;
    let low_candidates: &[f32] = if need_low_shift {
        &[150.0, 185.0, 220.0, 260.0]
    } else {
        &[150.0, 180.0]
    };
    let high_candidates: &[f32] = &[2400.0, 2900.0, 3500.0];

    let mut best_low_cut = cfg.bands.first().map(|b| b.cutoff_hz).unwrap_or(150.0);
    let mut best_low_contrast = -1.0f32;
    for &lc in low_candidates {
        let mut trial = cfg.clone();
        if let Some(b) = trial.bands.get_mut(0) {
            b.cutoff_hz = lc;
        }
        let tf = extract_hop_features(captured_mono, srf, &trial);
        let c = band_event_contrast(&tf, 0, &manifest.kicks, body_start_s, stretch, manifest.body_duration_s);
        if c > best_low_contrast {
            best_low_contrast = c;
            best_low_cut = lc;
        }
    }

    let mut best_high_cut = cfg.bands.get(2).map(|b| b.cutoff_hz).unwrap_or(3500.0);
    let mut best_high_contrast = -1.0f32;
    for &hc in high_candidates {
        let mut trial = cfg.clone();
        if let Some(b) = trial.bands.get_mut(2) {
            b.cutoff_hz = hc;
        }
        let tf = extract_hop_features(captured_mono, srf, &trial);
        let c = band_event_contrast(&tf, 2, &manifest.snares, body_start_s, stretch, manifest.body_duration_s);
        if c > best_high_contrast {
            best_high_contrast = c;
            best_high_cut = hc;
        }
    }

    if let Some(b0) = cfg.bands.get_mut(0) {
        if (b0.cutoff_hz - best_low_cut).abs() > 1.0 {
            notes.push(format!(
                "low.cutoff_hz: {:.0} -> {:.0} Гц (контраст кика {:.2}x)",
                b0.cutoff_hz, best_low_cut, best_low_contrast
            ));
        }
        b0.cutoff_hz = best_low_cut;
    }
    if let Some(b2) = cfg.bands.get_mut(2) {
        if (b2.cutoff_hz - best_high_cut).abs() > 1.0 {
            notes.push(format!(
                "high.cutoff_hz: {:.0} -> {:.0} Гц (контраст снейра {:.2}x)",
                b2.cutoff_hz, best_high_cut, best_high_contrast
            ));
        }
        b2.cutoff_hz = best_high_cut;
    }

    // Финальное извлечение фич на выбранных фильтрах
    let feats = extract_hop_features(captured_mono, srf, &cfg);
    let body_feats: Vec<&HopFeature> = feats
        .iter()
        .filter(|f| {
            let rel = (f.t_s - body_start_s) / stretch;
            rel >= 0.0 && rel <= manifest.body_duration_s
        })
        .collect();

    // Выравнивание pregain полос так, чтобы P92 каждой полосы выходила в удобную рабочую шкалу `~0.55`
    let target_brms_p92 = [0.55f32, 0.50, 0.55];
    let mut noise_brms = [0.0f32; 3];
    let sil_t0 = sync.start_sample as f32 / srf + super::sweep::SILENCE_MEAS_START_S;
    let sil_t1 = sync.start_sample as f32 / srf + super::sweep::SILENCE_MEAS_END_S;

    for i in 0..3 {
        let vals: Vec<f32> = body_feats.iter().map(|f| f.band_raw_rms[i]).collect();
        let p92 = percentile(&vals, 0.92).max(1e-4);
        let pregain = (target_brms_p92[i] / p92).clamp(0.25, 16.0);
        if let Some(b) = cfg.bands.get_mut(i) {
            b.pregain = pregain;
        }
        let sil_vals: Vec<f32> = feats
            .iter()
            .filter(|f| f.t_s >= sil_t0 && f.t_s <= sil_t1)
            .map(|f| f.band_raw_rms[i] * pregain)
            .collect();
        noise_brms[i] = percentile(&sil_vals, 0.95);
    }

    // ── Стадия 3: непрерывные OSC-каналы (/low, /mid, /high и spectral) ──
    for (i, &nb) in noise_brms.iter().enumerate() {
        let Some(b) = cfg.bands.get_mut(i) else { continue };
        let brms_vals: Vec<f32> = body_feats.iter().map(|f| f.band_raw_rms[i] * b.pregain).collect();
        let p10 = percentile(&brms_vals, 0.10);
        let p95 = percentile(&brms_vals, 0.95);
        b.add = 0.0;
        let thr_max = (p95 * 0.6).max(0.02);
        b.threshold = (nb * 1.4).max(p10 * 0.55).clamp(0.01, thr_max);
        let span = (p95 - b.threshold).max(0.05);
        b.gain = (0.90 / span).clamp(0.4, 8.0);
    }

    let centroids: Vec<f32> = body_feats
        .iter()
        .filter(|f| f.input_rms > 0.01)
        .map(|f| f.centroid_bins)
        .collect();
    if centroids.len() > 8 {
        let lo = percentile(&centroids, 0.05);
        let hi = percentile(&centroids, 0.95).max(lo + 4.0);
        cfg.spectral.centroid_lo = lo;
        cfg.spectral.centroid_hi = hi;
    }
    let (fms_e, sms_e) = compute_smoothed_energies(
        &feats,
        srf,
        cfg.spectral.fms_smooth_s.max(0.1),
        cfg.spectral.sms_smooth_s.max(1.0),
    );
    let mut fms_body = Vec::new();
    let mut sms_body = Vec::new();
    for (f, (&fe, &se)) in feats.iter().zip(fms_e.iter().zip(&sms_e)) {
        let rel = (f.t_s - body_start_s) / stretch;
        if rel >= 0.0 && rel <= manifest.body_duration_s {
            fms_body.push(fe);
            sms_body.push(se);
        }
    }
    if fms_body.len() > 8 {
        let f_lo = percentile(&fms_body, 0.05);
        let f_hi = percentile(&fms_body, 0.98).max(f_lo + 10.0);
        cfg.spectral.fms_lo = f_lo;
        cfg.spectral.fms_hi = f_hi;
        let s_lo = percentile(&sms_body, 0.10);
        let s_hi = percentile(&sms_body, 0.95).max(s_lo + 10.0);
        cfg.spectral.sms_lo = s_lo;
        cfg.spectral.sms_hi = s_hi;
    }

    // ── Стадия 4: Supervised-оптимизация детекторов (`kick`, `snare`, `rythm`) и адаптива ──
    let hop_dt = SIM_HOP_SIZE as f32 / srf;
    let times_rel: Vec<f32> = feats.iter().map(|f| (f.t_s - body_start_s) / stretch).collect();

    // Прогоняем контроллер Lag 1 раз, чтобы знать траекторию `lag(t)` по всей записи!
    let mut ctl_sim = Controller::default();
    let mut lag_trace = Vec::with_capacity(feats.len());
    for f in &feats {
        let c = ctl_sim.step(f.input_rms, &cfg.control, hop_dt);
        lag_trace.push(c.lag_value);
    }

    // Вычисляем характерные значения lag в тихой и громкой секциях
    let mut lag_quiet_vals = Vec::new();
    let mut lag_loud_vals = Vec::new();
    for (&rel, &l) in times_rel.iter().zip(&lag_trace) {
        if rel < 0.0 || rel > manifest.body_duration_s {
            continue;
        }
        let sec = manifest.sections.iter().find(|s| rel >= s.t0 && rel <= s.t1);
        match sec.map(|s| s.role) {
            Some(SectionRole::QuietBreak) => lag_quiet_vals.push(l),
            Some(SectionRole::LoudDrop) => lag_loud_vals.push(l),
            None => lag_loud_vals.push(l),
        }
    }
    let l_quiet = if !lag_quiet_vals.is_empty() {
        percentile(&lag_quiet_vals, 0.50)
    } else {
        percentile(&lag_loud_vals, 0.20)
    };
    let l_loud = if !lag_loud_vals.is_empty() {
        percentile(&lag_loud_vals, 0.75)
    } else {
        l_quiet + 0.05
    };

    // Нижняя граница retrigger_s в акустическом режиме (защита от гула реверберации RT20)
    let min_kick_retrig = if mode == CalibMode::AcousticMic {
        (diag.rt20_low_s * 0.30).clamp(0.09, 0.16)
    } else {
        0.075
    };
    let min_snare_retrig = if mode == CalibMode::AcousticMic {
        (diag.rt20_high_s * 0.30).clamp(0.085, 0.16)
    } else {
        0.075
    };
    let force_hyst = mode == CalibMode::AcousticMic;

    // Помощник оптимизации одного адаптивного канала (kick или snare)
    let optimize_adaptive_channel = |band_idx: usize,
                                     pregain: f32,
                                     noise_floor: f32,
                                     events: &[TrackEvent],
                                     trap_kinds: &[TrapKind],
                                     min_retrig: f32|
     -> (GainCfg, SigmoidCfg, f32, f32, bool, f32) {
        let vals: Vec<f32> = feats.iter().map(|f| f.band_raw_rms[band_idx] * pregain).collect();
        let body_vals: Vec<f32> = body_feats
            .iter()
            .map(|f| f.band_raw_rms[band_idx] * pregain)
            .collect();
        let v_max = percentile(&body_vals, 0.99).max(0.15);
        // На шумном микрофоне (гул вентилятора/комнаты) noise_floor * 1.8 может превысить v_max —
        // ограничиваем пол сверху, чтобы оптимизатор не падал в clamp и мог поймать реальные пики.
        let floor_thr = (noise_floor * 1.8).clamp(0.04, (v_max * 0.70).max(0.05));
        let lo_cap = (v_max * 0.95).max(floor_thr + 0.02);
        let hi_cap = (v_max * 0.98).max(lo_cap + 0.01);

        let retrig_grid = [min_retrig, (min_retrig + 0.035).min(0.22), (min_retrig + 0.075).min(0.28)];
        let hyst_grid: &[(bool, f32)] = if force_hyst {
            &[(true, 0.025), (true, 0.055), (true, 0.09)]
        } else {
            &[(false, 0.02), (true, 0.03), (true, 0.06)]
        };

        let mut best_score = -1.0f32;
        let mut best_t_lo = (v_max * 0.35).max(floor_thr);
        let mut best_t_hi = (v_max * 0.55).max(best_t_lo);
        let mut best_retrig = min_retrig;
        let mut best_hyst_on = force_hyst;
        let mut best_hyst = 0.03f32;

        let mut thrs_buf = vec![0.0f32; vals.len()];

        // Грубая сетка по (thr_quiet, thr_loud)
        let n_steps = 9usize;
        for i_lo in 0..n_steps {
            let t_lo = floor_thr + (v_max * 0.85 - floor_thr).max(0.05) * (i_lo as f32 / (n_steps - 1) as f32);
            for i_hi in i_lo..n_steps {
                let t_hi = floor_thr + (v_max * 0.92 - floor_thr).max(0.05) * (i_hi as f32 / (n_steps - 1) as f32);
                let (map, sig) = fit_sigmoid_for_two_points(l_quiet, t_lo, l_loud, t_hi);
                for (dst, &l) in thrs_buf.iter_mut().zip(&lag_trace) {
                    *dst = sig.eval(map.apply(l));
                }
                for &rt in &retrig_grid {
                    for &(h_on, h_val) in hyst_grid {
                        let hits = sim_single_detector(
                            &vals,
                            &thrs_buf,
                            &times_rel,
                            SingleDetParams {
                                retrigger_s: rt,
                                hyst_on: h_on,
                                hyst: h_val,
                                hop_dt,
                                body_dur_s: manifest.body_duration_s,
                            },
                        );
                        let sc = evaluate_channel(&hits, events, &manifest.traps, trap_kinds);
                        // Микро-предпочтение более высокому порогу при равном F-score (устойчивее к шуму)
                        let objective = sc.f_beta + 0.004 * (t_lo + t_hi) / v_max.max(0.1);
                        if objective > best_score {
                            best_score = objective;
                            best_t_lo = t_lo;
                            best_t_hi = t_hi;
                            best_retrig = rt;
                            best_hyst_on = h_on;
                            best_hyst = h_val;
                        }
                    }
                }
            }
        }

        // Локальное уточнение (Coordinate Descent) вокруг лучшей точки
        let mut step = v_max * 0.06;
        for _ in 0..5 {
            for &(d_lo, d_hi) in &[
                (step, 0.0),
                (-step, 0.0),
                (0.0, step),
                (0.0, -step),
                (step, step),
                (-step, -step),
            ] {
                let t_lo = (best_t_lo + d_lo).clamp(floor_thr, lo_cap);
                let t_hi = (best_t_hi + d_hi).clamp(t_lo, hi_cap);
                let (map, sig) = fit_sigmoid_for_two_points(l_quiet, t_lo, l_loud, t_hi);
                for (dst, &l) in thrs_buf.iter_mut().zip(&lag_trace) {
                    *dst = sig.eval(map.apply(l));
                }
                let hits = sim_single_detector(
                    &vals,
                    &thrs_buf,
                    &times_rel,
                    SingleDetParams {
                        retrigger_s: best_retrig,
                        hyst_on: best_hyst_on,
                        hyst: best_hyst,
                        hop_dt,
                        body_dur_s: manifest.body_duration_s,
                    },
                );
                let sc = evaluate_channel(&hits, events, &manifest.traps, trap_kinds);
                let objective = sc.f_beta + 0.004 * (t_lo + t_hi) / v_max.max(0.1);
                if objective > best_score {
                    best_score = objective;
                    best_t_lo = t_lo;
                    best_t_hi = t_hi;
                }
            }
            step *= 0.5;
        }

        let (map, sig) = fit_sigmoid_for_two_points(l_quiet, best_t_lo, l_loud, best_t_hi);
        let manual_thr = 0.5 * (best_t_lo + best_t_hi);
        (map, sig, manual_thr, best_retrig, best_hyst_on, best_hyst)
    };

    // Оптимизируем Kick
    let low_pre = cfg.bands.first().map(|b| b.pregain).unwrap_or(1.0);
    let (k_map, k_sig, k_man, k_rt, k_hon, k_hval) = optimize_adaptive_channel(
        0,
        low_pre,
        noise_brms[0],
        &manifest.kicks,
        &[
            TrapKind::SustainedSubBass,
            TrapKind::LoudMelodicBreak,
            TrapKind::Silence,
        ],
        min_kick_retrig,
    );
    cfg.control.kick_map = k_map;
    cfg.control.kick_sigmoid = k_sig;
    if let Some(kd) = cfg.detectors.get_mut(0) {
        kd.threshold = k_man;
        kd.retrigger_s = k_rt;
        kd.hysteresis_enabled = k_hon;
        kd.hysteresis = k_hval;
        kd.trigger_hold_enabled = true;
        kd.trigger_hold_s = (1.5 / cfg.osc_rate_hz.max(15.0)).max(0.04);
    }

    // Оптимизируем Snare
    let high_pre = cfg.bands.get(2).map(|b| b.pregain).unwrap_or(4.0);
    let (s_map, s_sig, s_man, s_rt, s_hon, s_hval) = optimize_adaptive_channel(
        2,
        high_pre,
        noise_brms[2],
        &manifest.snares,
        &[
            TrapKind::HiHatRollNoSnare,
            TrapKind::LoudMelodicBreak,
            TrapKind::Silence,
        ],
        min_snare_retrig,
    );
    cfg.control.snare_map = s_map;
    cfg.control.snare_sigmoid = s_sig;
    if let Some(sd) = cfg.detectors.get_mut(1) {
        sd.threshold = s_man;
        sd.retrigger_s = s_rt;
        sd.hysteresis_enabled = s_hon;
        sd.hysteresis = s_hval;
        sd.trigger_hold_enabled = true;
        sd.trigger_hold_s = (1.5 / cfg.osc_rate_hz.max(15.0)).max(0.04);
    }

    // Оптимизируем Rythm (ручной порог по flux_norm)
    let flux_vals: Vec<f32> = feats.iter().map(|f| f.flux_norm).collect();
    let mut best_r_score = -1.0f32;
    let mut best_r_thr = 0.45f32;
    let mut best_r_rt = 0.12f32;
    let mut best_r_hyst = 0.03f32;
    let mut r_thrs = vec![0.45f32; flux_vals.len()];
    for t_idx in 0..16 {
        let thr = 0.15 + 0.70 * (t_idx as f32 / 15.0);
        r_thrs.fill(thr);
        for &rt in &[0.08f32, 0.12, 0.16, 0.22] {
            for &hy in &[0.02f32, 0.06] {
                let hits = sim_single_detector(
                    &flux_vals,
                    &r_thrs,
                    &times_rel,
                    SingleDetParams {
                        retrigger_s: rt,
                        hyst_on: true,
                        hyst: hy,
                        hop_dt,
                        body_dur_s: manifest.body_duration_s,
                    },
                );
                let sc = evaluate_channel(&hits, &manifest.rythms, &manifest.traps, &[TrapKind::Silence]);
                if sc.f_beta > best_r_score {
                    best_r_score = sc.f_beta;
                    best_r_thr = thr;
                    best_r_rt = rt;
                    best_r_hyst = hy;
                }
            }
        }
    }
    if let Some(rd) = cfg.detectors.get_mut(2) {
        rd.threshold = best_r_thr;
        rd.retrigger_s = best_r_rt;
        rd.hysteresis_enabled = true;
        rd.hysteresis = best_r_hyst;
        rd.trigger_hold_enabled = true;
        rd.trigger_hold_s = (1.5 / cfg.osc_rate_hz.max(15.0)).max(0.05);
    }

    cfg.control.enabled = true;

    // Настраиваем Silence Gate выше измеренного шума тракта, но с безопасным запасом ниже тихого тела трека.
    let scaled_noise = (diag.noise_rms_raw * cfg.input_gain.gain).max(1e-5);
    let body_p10_rms = percentile(
        &body_feats.iter().map(|f| f.input_rms).collect::<Vec<_>>(),
        0.10,
    )
    .max(1e-4);
    let gate_lin = (scaled_noise * 1.4).min(body_p10_rms * 0.45).max(1e-4);
    cfg.detection.silence_gate_enabled = true;
    cfg.detection.silence_gate_db = (20.0 * gate_lin.log10()).clamp(-72.0, -28.0);
    cfg.detection.mode = crate::config::DetectorMode::ClassicRms;

    let classic_score = evaluate_all(&feats, srf, &cfg, manifest, body_start_s, stretch);

    // ── Стадия 4B: оптимизация транзиентного режима `TransientSuperFlux` + сравнение с Classic ──
    let mut sf_cfg = cfg.clone();
    sf_cfg.detection.mode = crate::config::DetectorMode::TransientSuperFlux;
    sf_cfg.detection.pll_beat_phase = true;
    sf_cfg.detection.kick_hi_hz = if need_low_shift {
        best_low_cut.clamp(160.0, 260.0)
    } else {
        145.0
    };
    let sf_feats = if (sf_cfg.detection.kick_hi_hz - cfg.detection.kick_hi_hz).abs() > 1.0 {
        extract_hop_features(captured_mono, srf, &sf_cfg)
    } else {
        feats.clone()
    };
    let sf_silence_lin = 10f32.powf(sf_cfg.detection.silence_gate_db / 20.0);
    let mut sf_silenced = Vec::with_capacity(sf_feats.len());
    let mut sf_silence_timer = 0.0f32;
    for f in &sf_feats {
        let sil = if sf_cfg.detection.silence_gate_enabled && f.input_rms < sf_silence_lin {
            sf_silence_timer += hop_dt;
            sf_silence_timer >= 0.15
        } else {
            sf_silence_timer = 0.0;
            false
        };
        sf_silenced.push(sil);
    }

    let optimize_sf_channel = |odf_vals: &[f32],
                               events: &[TrackEvent],
                               trap_kinds: &[TrapKind],
                               min_rt: f32|
     -> (f32, f32, f32) {
        let body_odf: Vec<f32> = odf_vals
            .iter()
            .zip(&times_rel)
            .filter_map(|(&v, &t)| if t >= 0.0 && t <= manifest.body_duration_s { Some(v) } else { None })
            .collect();
        let p98 = percentile(&body_odf, 0.98).max(0.05);
        // Предвычисляем скользящую медиану 1 раз на канал (идентично MedianPeakDetector) — ~70x быстрее!
        let target_len = ((sf_cfg.detection.median_window_s.clamp(0.15, 2.5)) / hop_dt.max(1e-4))
            .round() as usize;
        let target_len = target_len.clamp(8, 512);
        let mut medians = vec![0.0f32; odf_vals.len()];
        let mut scratch = Vec::with_capacity(target_len);
        for i in 0..odf_vals.len() {
            let start = (i + 1).saturating_sub(target_len);
            scratch.clear();
            scratch.extend_from_slice(&odf_vals[start..=i]);
            let mid = scratch.len() / 2;
            let (_, m, _) = scratch.select_nth_unstable_by(mid, f32::total_cmp);
            medians[i] = *m;
        }

        let alphas = [1.1f32, 1.4, 1.8, 2.3, 2.9, 3.6, 4.5, 5.6];
        let floor_fracs = [0.06f32, 0.14, 0.24, 0.36, 0.50, 0.65];
        let rts = [min_rt, (min_rt + 0.045).min(0.24), (min_rt + 0.09).min(0.30)];

        let mut best_obj = -1.0f32;
        let mut best_a = 2.4f32;
        let mut best_fl = p98 * 0.16;
        let mut best_rt = min_rt;
        let mut hits = Vec::new();

        for &a in &alphas {
            let a_eff = a.max(0.5);
            for &ff in &floor_fracs {
                let fl = (p98 * ff).clamp(0.005, 1.5);
                let fl_eff = fl.max(1e-4);
                for &rt in &rts {
                    let rt_eff = rt.max(0.045);
                    let mut prev2 = 0.0f32;
                    let mut prev1 = 0.0f32;
                    let mut prev1_thr = 0.0f32;
                    let mut cooldown = 0.0f32;
                    hits.clear();
                    for i in 0..odf_vals.len() {
                        if cooldown > 0.0 {
                            cooldown -= hop_dt;
                        }
                        let odf = odf_vals[i];
                        let cur_thr = (a_eff * medians[i] + fl_eff).max(fl_eff);
                        let is_peak = prev1 >= prev2 && prev1 > odf && prev1 > prev1_thr;
                        if !sf_silenced[i] && is_peak && cooldown <= 0.0 {
                            cooldown = rt_eff;
                            let t = times_rel[i];
                            if t >= -0.05 && t <= manifest.body_duration_s + 0.05 {
                                hits.push(t);
                            }
                        }
                        prev2 = prev1;
                        prev1 = odf;
                        prev1_thr = cur_thr;
                    }
                    let sc = evaluate_channel(&hits, events, &manifest.traps, trap_kinds);
                    if sc.f_beta > best_obj {
                        best_obj = sc.f_beta;
                        best_a = a;
                        best_fl = fl;
                        best_rt = rt;
                    }
                }
            }
        }
        (best_a, best_fl, best_rt)
    };

    let sf_k_odf: Vec<f32> = sf_feats.iter().map(|f| f.sf_kick).collect();
    let sf_s_odf: Vec<f32> = sf_feats.iter().map(|f| f.sf_snare).collect();
    let sf_r_odf: Vec<f32> = sf_feats.iter().map(|f| f.sf_rythm).collect();

    let (ka, kfl, krt) = optimize_sf_channel(
        &sf_k_odf,
        &manifest.kicks,
        &[TrapKind::SustainedSubBass, TrapKind::LoudMelodicBreak, TrapKind::Silence],
        min_kick_retrig.max(0.11),
    );
    let (sa, sfl, srt) = optimize_sf_channel(
        &sf_s_odf,
        &manifest.snares,
        &[TrapKind::HiHatRollNoSnare, TrapKind::LoudMelodicBreak, TrapKind::Silence],
        min_snare_retrig.max(0.11),
    );
    let (ra, rfl, rrt) = optimize_sf_channel(
        &sf_r_odf,
        &manifest.rythms,
        &[TrapKind::Silence],
        0.09,
    );

    sf_cfg.detection.kick_alpha = ka;
    sf_cfg.detection.kick_floor = kfl;
    sf_cfg.detection.snare_alpha = sa;
    sf_cfg.detection.snare_floor = sfl;
    sf_cfg.detection.rythm_alpha = ra;
    sf_cfg.detection.rythm_floor = rfl;
    if let Some(d) = sf_cfg.detectors.get_mut(0) { d.retrigger_s = krt; }
    if let Some(d) = sf_cfg.detectors.get_mut(1) { d.retrigger_s = srt; }
    if let Some(d) = sf_cfg.detectors.get_mut(2) { d.retrigger_s = rrt; }

    let sf_score = evaluate_all(&sf_feats, srf, &sf_cfg, manifest, body_start_s, stretch);

    // ── Стадия 4C: быстрый подбор порогов для NeuralTcn и сравнение всех 3 режимов ──
    let mut nn_cfg = sf_cfg.clone();
    nn_cfg.detection.mode = crate::config::DetectorMode::NeuralTcn;
    let optimize_nn_ch = |probs: &[f32], events: &[TrackEvent], trap_kinds: &[TrapKind], min_rt: f32| -> f32 {
        let mut best_f = -1.0f32;
        let mut best_t = 0.55f32;
        let mut thrs = vec![0.55f32; probs.len()];
        for ti in 0..15 {
            let t = 0.25 + 0.65 * (ti as f32 / 14.0);
            thrs.fill(t);
            let hits = sim_single_detector(
                probs,
                &thrs,
                &times_rel,
                SingleDetParams {
                    retrigger_s: min_rt,
                    hyst_on: true,
                    hyst: 0.08,
                    hop_dt,
                    body_dur_s: manifest.body_duration_s,
                },
            );
            let sc = evaluate_channel(&hits, events, &manifest.traps, trap_kinds);
            if sc.f_beta > best_f {
                best_f = sc.f_beta;
                best_t = t;
            }
        }
        best_t
    };
    let nn_k: Vec<f32> = feats.iter().map(|f| f.nn_kick).collect();
    let nn_s: Vec<f32> = feats.iter().map(|f| f.nn_snare).collect();
    let nn_r: Vec<f32> = feats.iter().map(|f| f.nn_rythm).collect();
    let nn_k_rt = min_kick_retrig.max(0.11);
    let nn_s_rt = min_snare_retrig.max(0.11);
    let nn_r_rt = 0.09f32;
    nn_cfg.detection.neural_thresh = [
        optimize_nn_ch(&nn_k, &manifest.kicks, &[TrapKind::SustainedSubBass, TrapKind::LoudMelodicBreak, TrapKind::Silence], nn_k_rt),
        optimize_nn_ch(&nn_s, &manifest.snares, &[TrapKind::HiHatRollNoSnare, TrapKind::LoudMelodicBreak, TrapKind::Silence], nn_s_rt),
        optimize_nn_ch(&nn_r, &manifest.rythms, &[TrapKind::Silence], nn_r_rt),
    ];
    for (idx, rt) in [(0usize, nn_k_rt), (1, nn_s_rt), (2, nn_r_rt)] {
        if let Some(d) = nn_cfg.detectors.get_mut(idx) {
            d.retrigger_s = rt;
            d.hysteresis_enabled = true;
            d.hysteresis = 0.08;
        }
    }
    let nn_score = evaluate_all(&feats, srf, &nn_cfg, manifest, body_start_s, stretch);

    let total_metric = |sc: &Scorecard| sc.kick.f_beta + sc.snare.f_beta + 0.5 * sc.rythm.f_beta;
    let classic_tot = total_metric(&classic_score);
    let sf_tot = total_metric(&sf_score);
    let nn_tot = total_metric(&nn_score);

    let (final_cfg, after_score) = if nn_tot > sf_tot + 0.02 && nn_tot > classic_tot + 0.02 {
        notes.push(format!(
            "Выбран режим Neural (TCN): суммарный F={nn_tot:.2} против SuperFlux F={sf_tot:.2} и Classic F={classic_tot:.2} (пороги P={:.2}/{:.2}/{:.2}).",
            nn_cfg.detection.neural_thresh[0],
            nn_cfg.detection.neural_thresh[1],
            nn_cfg.detection.neural_thresh[2],
        ));
        (nn_cfg, nn_score)
    } else if sf_tot >= classic_tot - 0.02 {
        sf_cfg.detection.neural_thresh = nn_cfg.detection.neural_thresh;
        notes.push(format!(
            "Выбран режим Transient (SuperFlux + PLL): суммарный F={sf_tot:.2} против Classic F={classic_tot:.2} и Neural F={nn_tot:.2} (kick α={ka:.1}, snare α={sa:.1}, Silence Gate {:.0} дБ).",
            sf_cfg.detection.silence_gate_db
        ));
        (sf_cfg, sf_score)
    } else {
        // Сохраняем откалиброванные параметры SuperFlux внутри cfg.detection, чтобы при ручном переключении они уже были готовы!
        cfg.detection = sf_cfg.detection;
        cfg.detection.neural_thresh = nn_cfg.detection.neural_thresh;
        cfg.detection.mode = crate::config::DetectorMode::ClassicRms;
        notes.push(format!(
            "Выбран режим Classic (RMS): F={classic_tot:.2} против SuperFlux F={sf_tot:.2} и Neural F={nn_tot:.2} (Silence Gate {:.0} дБ).",
            cfg.detection.silence_gate_db
        ));
        (cfg, classic_score)
    };

    if mode == CalibMode::AcousticMic {
        notes.push(format!(
            "Акустический режим: RT20 low/high = {:.2}/{:.2} с, гистерезис принудительно включён.",
            diag.rt20_low_s, diag.rt20_high_s
        ));
    }

    Ok(CalibResult {
        track_title: manifest.title.clone(),
        track_id: manifest.track_id,
        mode,
        sync,
        diagnostics: diag,
        before: before_score,
        after: after_score,
        calibrated_config: final_cfg,
        summary_notes: notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calib::chirp::PreambleStyle;
    use crate::calib::manifest::CALIB_SAMPLE_RATE;
    use crate::calib::synth::generate_quick_check;

    #[test]
    fn calibrates_attenuated_and_highpassed_acoustic_mic_chain() {
        let (clean, manifest) = generate_quick_check(PreambleStyle::FullTech);
        let sr = CALIB_SAMPLE_RATE;

        // Имитация сложного тракта: -16 dB + HPF 140 Гц (микрофон ноутбука) + задержка 90 мс + эхо + шум
        let mut hpf = crate::dsp::BiquadCascade::design(
            crate::config::FilterKind::HighPass,
            sr as f32,
            140.0,
            0.707,
            18.0,
        );
        let delay = (0.090 * sr as f32) as usize;
        let mut recorded = vec![0.0f32; delay + clean.len() + 2400];
        for (i, &s) in clean.iter().enumerate() {
            let y = hpf.process(s) * 0.16;
            recorded[delay + i] += y;
            if delay + i + 1200 < recorded.len() {
                recorded[delay + i + 1200] += y * 0.25;
            }
        }
        let mut rng: u32 = 0xCAFE_BABE;
        for s in &mut recorded {
            rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
            let n = ((rng >> 16) as f32 / 32768.0) - 1.0;
            *s += n * 0.003;
        }

        let base = Config::default();
        let res = calibrate_from_recording(
            &recorded,
            sr,
            &base,
            CalibMode::AcousticMic,
            Some(&manifest),
            std::path::Path::new("calib_tracks"),
        )
        .expect("calibration should succeed");

        assert!(
            res.diagnostics.f_low_knee_hz >= 90.0,
            "expected detected low knee >= 90Hz, got {}",
            res.diagnostics.f_low_knee_hz
        );
        assert!(
            res.calibrated_config.input_gain.gain > 2.5,
            "expected input_gain boost, got {}",
            res.calibrated_config.input_gain.gain
        );
        assert!(
            res.after.kick.f_beta > res.before.kick.f_beta && res.after.kick.f_beta >= 0.70,
            "kick F-beta before={:.2} after={:.2}",
            res.before.kick.f_beta,
            res.after.kick.f_beta
        );
        assert!(
            res.after.snare.f_beta >= 0.70,
            "snare F-beta before={:.2} after={:.2}",
            res.before.snare.f_beta,
            res.after.snare.f_beta
        );
    }

    #[test]
    fn calibrates_without_panicking_under_extreme_low_frequency_noise() {
        let (clean, manifest) = generate_quick_check(PreambleStyle::FullTech);
        let sr = CALIB_SAMPLE_RATE;
        let mut recorded = clean.clone();
        // Подмешиваем сильный гул 60 Гц прямо в участок тишины (имитация вентилятора/удара по столу у микрофона ноута)
        let s0 = (0.85 * sr as f32) as usize;
        let s1 = (1.70 * sr as f32) as usize;
        for (i, slot) in recorded[s0..s1].iter_mut().enumerate() {
            let t = i as f32 / sr as f32;
            *slot += (2.0 * std::f32::consts::PI * 60.0 * t).sin() * 0.45;
        }
        let res = calibrate_from_recording(
            &recorded,
            sr,
            &Config::default(),
            CalibMode::AcousticMic,
            Some(&manifest),
            std::path::Path::new("calib_tracks"),
        )
        .expect("must not panic even when noise_floor exceeds body v_max");
        assert!(res.calibrated_config.input_gain.gain.is_finite());
    }
}
