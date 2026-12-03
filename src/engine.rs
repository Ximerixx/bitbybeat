//! Worker-движок: audio-callback → кольцо → обработка на control-rate → метрики + OSC.

use crate::audio::AudioInput;
use crate::config::{DetectorMode, Source};
use crate::control::Controller;
use crate::detect::{BeatDetector, CounterBank};
use crate::dsp::{rms_power, BandBank, Spectrum};
use crate::diag;
use crate::neural::NeuralTcnAnalyzer;
use crate::onset::{MedianParams, MedianPeakDetector, SuperFluxAnalyzer};
use crate::osc_map::{build_snapshot, AnalysisFrame, TriggerState};
use crate::shared::{Metrics, Shared, SPECTRUM_DRAW_BINS};
use crate::tempo::BpmPllTracker;
use ringbuf::traits::{Consumer, Observer, Split};
use ringbuf::HeapRb;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

const FFT_SIZE: usize = 1024;
const RING_CAP: usize = 48000 * 2;
const HOP_SIZE: usize = 256;
const MAX_ACCUM_SAMPLES: usize = 8192;
const MAX_HOPS_PER_TICK: usize = 8;

pub fn spawn(shared: Arc<Shared>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        // Паника в движке иначе убивала бы поток молча: GUI продолжал бы показывать
        // застывшие метрики без единого намёка на причину.
        let guarded = std::panic::AssertUnwindSafe(|| run(Arc::clone(&shared)));
        if let Err(payload) = std::panic::catch_unwind(guarded) {
            let reason = panic_message(payload.as_ref());
            diag::error("engine", format!("движок аварийно остановлен: {reason}"));
            shared
                .metrics
                .note_engine_error(Some(format!("движок аварийно остановлен: {reason}")));
        }
    })
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "неизвестная причина".to_string()
    }
}

/// Детектор по индексу с безопасным запасным вариантом.
///
/// Список приходит из пользовательского RON и может быть короче трёх — раньше это была паника.
fn detector_or_disabled(detectors: &[crate::config::DetectorCfg], idx: usize, name: &str) -> crate::config::DetectorCfg {
    detectors.get(idx).cloned().unwrap_or_else(|| crate::config::DetectorCfg {
        name: name.into(),
        threshold: 1.0,
        retrigger_s: 0.0,
        active: false,
        hysteresis_enabled: false,
        hysteresis: 0.0,
        trigger_hold_enabled: false,
        trigger_hold_s: 0.05,
    })
}

/// Предупредить о неполном конфиге один раз на версию, а не на каждом тике.
fn warn_incomplete_config(cfg: &crate::config::Config) {
    if cfg.detectors.len() < 3 {
        diag::warn(
            "engine",
            format!(
                "в конфиге {} детектор(ов) вместо 3 — недостающие выключены",
                cfg.detectors.len()
            ),
        );
    }
    if cfg.bands.len() < 3 {
        diag::warn(
            "engine",
            format!("в конфиге {} полос(ы) вместо 3 — недостающие молчат", cfg.bands.len()),
        );
    }
}

/// Долить сэмплы в накопитель, обрезав самые старые при переполнении `> MAX_ACCUM_SAMPLES`,
/// и вернуть число готовых полных хопов на этот тик (`<= MAX_HOPS_PER_TICK`).
fn prepare_hops(accum: &mut Vec<f32>, incoming: &[f32]) -> usize {
    accum.extend_from_slice(incoming);
    if accum.len() > MAX_ACCUM_SAMPLES {
        let drop_n = accum.len() - MAX_ACCUM_SAMPLES;
        accum.drain(..drop_n);
    }
    (accum.len() / HOP_SIZE).min(MAX_HOPS_PER_TICK)
}

/// Защёлка мгновенных триггерных импульсов по всем хопам одного тика.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct TriggerLatch {
    kick: f32,
    snare: f32,
    rythm: f32,
    k4: f32,
    k8: f32,
    k16: f32,
    s4: f32,
    s8: f32,
    s16: f32,
}

impl TriggerLatch {
    fn record_hop(
        &mut self,
        kick_trig: f32,
        snare_trig: f32,
        rythm_trig: f32,
        k_counts: (f32, f32, f32),
        s_counts: (f32, f32, f32),
    ) {
        self.kick = self.kick.max(kick_trig);
        self.snare = self.snare.max(snare_trig);
        self.rythm = self.rythm.max(rythm_trig);
        self.k4 = self.k4.max(k_counts.0);
        self.k8 = self.k8.max(k_counts.1);
        self.k16 = self.k16.max(k_counts.2);
        self.s4 = self.s4.max(s_counts.0);
        self.s8 = self.s8.max(s_counts.1);
        self.s16 = self.s16.max(s_counts.2);
    }
}

#[derive(Clone, Default)]
struct HeldTickState {
    raw_input_rms: f32,
    input_rms: f32,
    brms: [f32; 3],
    levels: [f32; 3],
    ctl: crate::control::ControlOut,
    kick_gate: f32,
    kick_trig: f32,
    snare_gate: f32,
    snare_trig: f32,
    rythm_gate: f32,
    rythm_trig: f32,
    centroid: f32,
    fms: f32,
    sms: f32,
    flux_norm: f32,
    detect_val: [f32; 3],
    detect_thr: [f32; 3],
    beat_phase: f32,
    bpm: f32,
    bpm_confidence: f32,
    silenced: bool,
    kick_bar_pos: u32,
    snare_bar_pos: u32,
}

struct TickOutput {
    raw_input_rms: f32,
    input_rms: f32,
    brms: [f32; 3],
    levels: [f32; 3],
    ctl: crate::control::ControlOut,
    kick: (f32, f32),
    snare: (f32, f32),
    rythm: (f32, f32),
    kick_env: f32,
    snare_env: f32,
    rythm_env: f32,
    centroid: f32,
    fms: f32,
    sms: f32,
    flux: f32,
    #[allow(dead_code)]
    flux_norm: f32,
    detect_val: [f32; 3],
    detect_thr: [f32; 3],
    triggers_kick: (f32, f32, f32),
    triggers_snare: (f32, f32, f32),
    beat_phase: f32,
    bpm: f32,
    bpm_confidence: f32,
    silenced: bool,
    kick_bar_pos: u32,
    snare_bar_pos: u32,
    dsp_rms: f32,
}

struct DspPipeline {
    band_bank: BandBank,
    kick_det: BeatDetector,
    snare_det: BeatDetector,
    rythm_det: BeatDetector,
    superflux: SuperFluxAnalyzer,
    neural: NeuralTcnAnalyzer,
    sf_kick: MedianPeakDetector,
    sf_snare: MedianPeakDetector,
    sf_rythm: MedianPeakDetector,
    bpm_tracker: BpmPllTracker,
    kick_counts: CounterBank,
    snare_counts: CounterBank,
    controller: Controller,
    spectrum: Spectrum,
    fms_smooth: crate::dsp::SmoothFilter,
    sms_smooth: crate::dsp::SmoothFilter,
    accum: Vec<f32>,
    flux_peak: f32,
    silence_timer_s: f32,
    kick_env: f32,
    snare_env: f32,
    rythm_env: f32,
    prev_kick_trig: f32,
    held: HeldTickState,
}

impl DspPipeline {
    fn new(bands: &[crate::config::BandCfg], sample_rate: f32) -> Self {
        Self {
            band_bank: BandBank::new(bands, sample_rate),
            kick_det: BeatDetector::default(),
            snare_det: BeatDetector::default(),
            rythm_det: BeatDetector::default(),
            superflux: SuperFluxAnalyzer::new(sample_rate),
            neural: NeuralTcnAnalyzer::new(sample_rate),
            sf_kick: MedianPeakDetector::default(),
            sf_snare: MedianPeakDetector::default(),
            sf_rythm: MedianPeakDetector::default(),
            bpm_tracker: BpmPllTracker::default(),
            kick_counts: CounterBank::default(),
            snare_counts: CounterBank::default(),
            controller: Controller::default(),
            spectrum: Spectrum::new(FFT_SIZE),
            fms_smooth: crate::dsp::SmoothFilter::default(),
            sms_smooth: crate::dsp::SmoothFilter::default(),
            accum: Vec::with_capacity(MAX_ACCUM_SAMPLES),
            flux_peak: 1e-6,
            silence_timer_s: 0.0,
            kick_env: 0.0,
            snare_env: 0.0,
            rythm_env: 0.0,
            prev_kick_trig: 0.0,
            held: HeldTickState {
                bpm: 120.0,
                ..HeldTickState::default()
            },
        }
    }

    fn reset_detectors_on_mode_change(&mut self) {
        self.kick_det = BeatDetector::default();
        self.snare_det = BeatDetector::default();
        self.rythm_det = BeatDetector::default();
        self.superflux.reset();
        self.neural.reset();
        self.sf_kick.reset();
        self.sf_snare.reset();
        self.sf_rythm.reset();
        self.prev_kick_trig = 0.0;
    }

    fn reset_on_audio_restart(&mut self, bands: &[crate::config::BandCfg], sample_rate: f32) {
        self.band_bank.redesign(bands, sample_rate);
        self.kick_det = BeatDetector::default();
        self.snare_det = BeatDetector::default();
        self.rythm_det = BeatDetector::default();
        self.superflux.set_sample_rate(sample_rate);
        self.superflux.reset();
        self.neural.set_sample_rate(sample_rate);
        self.neural.reset();
        self.sf_kick.reset();
        self.sf_snare.reset();
        self.sf_rythm.reset();
        self.bpm_tracker.reset();
        self.kick_counts = CounterBank::default();
        self.snare_counts = CounterBank::default();
        self.controller = Controller::default();
        self.spectrum = Spectrum::new(FFT_SIZE);
        self.fms_smooth = crate::dsp::SmoothFilter::default();
        self.sms_smooth = crate::dsp::SmoothFilter::default();
        self.accum.clear();
        self.flux_peak = 1e-6;
        self.silence_timer_s = 0.0;
        self.kick_env = 0.0;
        self.snare_env = 0.0;
        self.rythm_env = 0.0;
        self.prev_kick_trig = 0.0;
        self.held = HeldTickState {
            bpm: 120.0,
            ..HeldTickState::default()
        };
    }

    fn step_tick(
        &mut self,
        cfg: &crate::config::Config,
        incoming: &[f32],
        has_audio: bool,
        sample_rate: f32,
        dt: f32,
    ) -> TickOutput {
        let mut kd = detector_or_disabled(&cfg.detectors, 0, "kick");
        let mut sd = detector_or_disabled(&cfg.detectors, 1, "snare");
        let rd = detector_or_disabled(&cfg.detectors, 2, "rythm");

        if !has_audio {
            self.accum.clear();
            let ctl = self.controller.step(0.0, &cfg.control, dt);
            let adaptive_gains = [ctl.low_gain, ctl.mid_gain, ctl.high_gain];
            let (brms, levels) = self.band_bank.process_frame(
                &[],
                &cfg.bands,
                adaptive_gains,
                cfg.control.enabled,
                dt,
            );
            let centroid = cfg.spectral.centroid(self.spectrum.centroid_bins);
            let e = self.spectrum.energy;
            let fms_e = self
                .fms_smooth
                .process(e, cfg.spectral.fms_smooth_s.max(0.0), dt);
            let sms_e = self
                .sms_smooth
                .process(e, cfg.spectral.sms_smooth_s.max(0.0), dt);
            let fms = cfg.spectral.fms(fms_e);
            let sms = cfg.spectral.sms(sms_e);

            if cfg.control.enabled {
                kd.threshold = ctl.kick_thresh;
                sd.threshold = ctl.snare_thresh;
            }

            let flux_norm = 0.0;

            let kick = self.kick_det.process(0.0, &kd, dt);
            let snare = self.snare_det.process(0.0, &sd, dt);
            let rythm = self.rythm_det.process(0.0, &rd, dt);

            let env_decay = (-dt / 0.12).exp();
            self.kick_env = (self.kick_env * env_decay).max(kick.1);
            self.snare_env = (self.snare_env * env_decay).max(snare.0.max(snare.1));
            self.rythm_env = (self.rythm_env * env_decay).max(rythm.1);

            let triggers_kick = self.kick_counts.process(kick.1);
            let triggers_snare = self.snare_counts.process(snare.1);
            let beat_phase = self.kick_counts.c4.phase();
            let dsp_rms = if cfg.dsp_rmspower {
                cfg.dsp_gain.apply(0.0)
            } else {
                0.0
            };

            self.held = HeldTickState {
                raw_input_rms: 0.0,
                input_rms: 0.0,
                brms,
                levels,
                ctl,
                kick_gate: kick.0,
                kick_trig: kick.1,
                snare_gate: snare.0,
                snare_trig: snare.1,
                rythm_gate: rythm.0,
                rythm_trig: rythm.1,
                centroid,
                fms,
                sms,
                flux_norm,
                detect_val: [brms[0], brms[2], flux_norm],
                detect_thr: [kd.threshold, sd.threshold, rd.threshold],
                beat_phase,
                bpm: self.bpm_tracker.bpm,
                bpm_confidence: 0.0,
                silenced: true,
                kick_bar_pos: self.kick_counts.c4.count(),
                snare_bar_pos: self.snare_counts.c4.count(),
            };

            return TickOutput {
                raw_input_rms: 0.0,
                input_rms: 0.0,
                brms,
                levels,
                ctl,
                kick,
                snare,
                rythm,
                kick_env: self.kick_env,
                snare_env: self.snare_env,
                rythm_env: self.rythm_env,
                centroid,
                fms,
                sms,
                flux: self.spectrum.flux,
                flux_norm,
                detect_val: self.held.detect_val,
                detect_thr: self.held.detect_thr,
                triggers_kick,
                triggers_snare,
                beat_phase,
                bpm: self.bpm_tracker.bpm,
                bpm_confidence: 0.0,
                silenced: true,
                kick_bar_pos: self.held.kick_bar_pos,
                snare_bar_pos: self.held.snare_bar_pos,
                dsp_rms,
            };
        }

        let n_hops = prepare_hops(&mut self.accum, incoming);
        if n_hops == 0 {
            let env_decay = (-dt / 0.12).exp();
            self.kick_env *= env_decay;
            self.snare_env *= env_decay;
            self.rythm_env *= env_decay;

            if !(kd.trigger_hold_enabled && kd.trigger_hold_s > 0.0) {
                self.held.kick_trig = 0.0;
            }
            if !(sd.trigger_hold_enabled && sd.trigger_hold_s > 0.0) {
                self.held.snare_trig = 0.0;
            }
            if !(rd.trigger_hold_enabled && rd.trigger_hold_s > 0.0) {
                self.held.rythm_trig = 0.0;
            }
            if cfg.control.enabled && cfg.detection.mode == DetectorMode::ClassicRms {
                kd.threshold = self.held.ctl.kick_thresh;
                sd.threshold = self.held.ctl.snare_thresh;
                self.held.detect_thr = [kd.threshold, sd.threshold, rd.threshold];
            }

            let dsp_rms = if cfg.dsp_rmspower {
                cfg.dsp_gain.apply(self.held.input_rms)
            } else {
                0.0
            };

            return TickOutput {
                raw_input_rms: self.held.raw_input_rms,
                input_rms: self.held.input_rms,
                brms: self.held.brms,
                levels: self.held.levels,
                ctl: self.held.ctl,
                kick: (self.held.kick_gate, self.held.kick_trig),
                snare: (self.held.snare_gate, self.held.snare_trig),
                rythm: (self.held.rythm_gate, self.held.rythm_trig),
                kick_env: self.kick_env,
                snare_env: self.snare_env,
                rythm_env: self.rythm_env,
                centroid: self.held.centroid,
                fms: self.held.fms,
                sms: self.held.sms,
                flux: self.spectrum.flux,
                flux_norm: self.held.flux_norm,
                detect_val: self.held.detect_val,
                detect_thr: self.held.detect_thr,
                triggers_kick: (0.0, 0.0, 0.0),
                triggers_snare: (0.0, 0.0, 0.0),
                beat_phase: self.held.beat_phase,
                bpm: self.held.bpm,
                bpm_confidence: self.held.bpm_confidence,
                silenced: self.held.silenced,
                kick_bar_pos: self.held.kick_bar_pos,
                snare_bar_pos: self.held.snare_bar_pos,
                dsp_rms,
            };
        }

        self.superflux.set_sample_rate(sample_rate);
        self.neural.set_sample_rate(sample_rate);
        let hop_dt = HOP_SIZE as f32 / sample_rate.max(1.0);
        let peak_decay = (-hop_dt / 3.0).exp();
        let env_decay = (-hop_dt / 0.12).exp();
        let silence_lin = if cfg.detection.silence_gate_enabled {
            10f32.powf(cfg.detection.silence_gate_db.clamp(-90.0, -10.0) / 20.0)
        } else {
            0.0
        };
        let mut latch = TriggerLatch::default();
        let mut hop_buf = [0.0f32; HOP_SIZE];

        let mut last_raw_input_rms = 0.0;
        let mut last_input_rms = 0.0;
        let mut last_brms = [0.0; 3];
        let mut last_levels = [0.0; 3];
        let mut last_ctl = crate::control::ControlOut::default();
        let mut last_kick = (0.0, 0.0);
        let mut last_snare = (0.0, 0.0);
        let mut last_rythm = (0.0, 0.0);
        let mut last_centroid = 0.0;
        let mut last_fms = 0.0;
        let mut last_sms = 0.0;
        let mut last_flux_norm = 0.0;
        let mut last_detect_val = [0.0; 3];
        let mut last_detect_thr = [kd.threshold, sd.threshold, rd.threshold];
        let mut last_silenced = false;

        for h in 0..n_hops {
            hop_buf.copy_from_slice(&self.accum[h * HOP_SIZE..(h + 1) * HOP_SIZE]);
            let (raw_rms, in_rms) = preprocess_input_frame(&mut hop_buf, cfg);
            // Silence Gate с удержанием 150 мс: не отрубает хвост групповой задержки LowPass 150 Гц на коротких ударах.
            let silenced = if cfg.detection.silence_gate_enabled && in_rms < silence_lin {
                self.silence_timer_s += hop_dt;
                self.silence_timer_s >= 0.15
            } else {
                self.silence_timer_s = 0.0;
                false
            };
            let ctl = self.controller.step(in_rms, &cfg.control, hop_dt);
            let adaptive_gains = [ctl.low_gain, ctl.mid_gain, ctl.high_gain];
            let (brms, levels) = self.band_bank.process_frame(
                &hop_buf,
                &cfg.bands,
                adaptive_gains,
                cfg.control.enabled,
                hop_dt,
            );

            self.spectrum.push_block(&hop_buf);
            let centroid = cfg.spectral.centroid(self.spectrum.centroid_bins);
            let e = self.spectrum.energy;
            let fms_e = self
                .fms_smooth
                .process(e, cfg.spectral.fms_smooth_s.max(0.0), hop_dt);
            let sms_e = self
                .sms_smooth
                .process(e, cfg.spectral.sms_smooth_s.max(0.0), hop_dt);
            let fms = cfg.spectral.fms(fms_e);
            let sms = cfg.spectral.sms(sms_e);

            if cfg.control.enabled {
                kd.threshold = ctl.kick_thresh;
                sd.threshold = ctl.snare_thresh;
            }

            if !silenced {
                self.flux_peak = (self.flux_peak * peak_decay)
                    .max(self.spectrum.flux)
                    .max(1e-6);
            }
            let flux_norm = if silenced {
                0.0
            } else {
                (self.spectrum.flux / self.flux_peak).clamp(0.0, 1.0)
            };

            let sf = if cfg.detection.mode == DetectorMode::NeuralTcn {
                Default::default()
            } else {
                self.superflux.process_hop_ex(
                    &hop_buf,
                    cfg.detection.kick_hi_hz,
                    cfg.detection.hpss_whitening,
                )
            };

            let (kick, snare, rythm, det_val, det_thr) = match cfg.detection.mode {
                DetectorMode::ClassicRms => {
                    let k_in = if silenced { 0.0 } else { brms[0] };
                    let s_in = if silenced { 0.0 } else { brms[2] };
                    let r_in = if silenced { 0.0 } else { flux_norm };
                    let k = self.kick_det.process(k_in, &kd, hop_dt);
                    let s = self.snare_det.process(s_in, &sd, hop_dt);
                    let r = self.rythm_det.process(r_in, &rd, hop_dt);
                    (
                        k,
                        s,
                        r,
                        [brms[0], brms[2], flux_norm],
                        [kd.threshold, sd.threshold, rd.threshold],
                    )
                }
                DetectorMode::TransientSuperFlux => {
                    let win = cfg.detection.median_window_s;
                    let k = self.sf_kick.process(
                        sf.kick_odf,
                        MedianParams {
                            alpha: cfg.detection.kick_alpha,
                            floor: cfg.detection.kick_floor,
                            window_s: win,
                        },
                        &kd,
                        hop_dt,
                        silenced,
                    );
                    let s = self.sf_snare.process(
                        sf.snare_odf,
                        MedianParams {
                            alpha: cfg.detection.snare_alpha,
                            floor: cfg.detection.snare_floor,
                            window_s: win,
                        },
                        &sd,
                        hop_dt,
                        silenced,
                    );
                    let r = self.sf_rythm.process(
                        sf.rythm_odf,
                        MedianParams {
                            alpha: cfg.detection.rythm_alpha,
                            floor: cfg.detection.rythm_floor,
                            window_s: win,
                        },
                        &rd,
                        hop_dt,
                        silenced,
                    );
                    (
                        k,
                        s,
                        r,
                        [sf.kick_odf, sf.snare_odf, sf.rythm_odf],
                        [
                            self.sf_kick.last_threshold,
                            self.sf_snare.last_threshold,
                            self.sf_rythm.last_threshold,
                        ],
                    )
                }
                DetectorMode::NeuralTcn => {
                    let probs = self.neural.process_hop(&hop_buf);
                    let mut n_kd = kd.clone();
                    let mut n_sd = sd.clone();
                    let mut n_rd = rd.clone();
                    // Адаптивный вероятностный гистерезис (25% от порога, но не выше 0.08):
                    // независим от шкалы Classic RMS и гарантирует отсутствие залипания даже при низком пороге P.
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
                    let k_in = if silenced { 0.0 } else { probs.kick };
                    let s_in = if silenced { 0.0 } else { probs.snare };
                    let r_in = if silenced { 0.0 } else { probs.rythm };
                    let k = self.kick_det.process(k_in, &n_kd, hop_dt);
                    let s = self.snare_det.process(s_in, &n_sd, hop_dt);
                    let r = self.rythm_det.process(r_in, &n_rd, hop_dt);
                    (
                        k,
                        s,
                        r,
                        [probs.kick, probs.snare, probs.rythm],
                        [n_kd.threshold, n_sd.threshold, n_rd.threshold],
                    )
                }
            };

            let combined_odf = if cfg.detection.mode == DetectorMode::NeuralTcn {
                0.65 * det_val[0] + 0.35 * det_val[2]
            } else {
                0.65 * sf.kick_odf + 0.35 * sf.rythm_odf
            };
            // Важно: передаём только передний фронт удара, иначе trigger_hold (~40 мс = 8 хопов)
            // прижимает PLL-фазу к 0.0 и тянет /bpm вниз к 70 BPM.
            let kick_impulse = kick.1 > 0.5 && self.prev_kick_trig <= 0.5;
            self.prev_kick_trig = kick.1;
            self.bpm_tracker
                .step(combined_odf, kick_impulse, hop_dt, silenced);

            self.kick_env = (self.kick_env * env_decay).max(kick.1);
            self.snare_env = (self.snare_env * env_decay).max(snare.0.max(snare.1));
            self.rythm_env = (self.rythm_env * env_decay).max(rythm.1);

            let kc = self.kick_counts.process(kick.1);
            let sc = self.snare_counts.process(snare.1);
            latch.record_hop(kick.1, snare.1, rythm.1, kc, sc);

            last_raw_input_rms = raw_rms;
            last_input_rms = in_rms;
            last_brms = brms;
            last_levels = levels;
            last_ctl = ctl;
            last_kick = kick;
            last_snare = snare;
            last_rythm = rythm;
            last_centroid = centroid;
            last_fms = fms;
            last_sms = sms;
            last_flux_norm = flux_norm;
            last_detect_val = det_val;
            last_detect_thr = det_thr;
            last_silenced = silenced;
        }
        self.accum.drain(..n_hops * HOP_SIZE);

        let beat_phase = if cfg.detection.pll_beat_phase {
            self.bpm_tracker.phase
        } else {
            self.kick_counts.c4.phase()
        };
        let bpm = self.bpm_tracker.bpm;
        let bpm_confidence = self.bpm_tracker.confidence;
        let kick_bar_pos = self.kick_counts.c4.count();
        let snare_bar_pos = self.snare_counts.c4.count();
        let dsp_rms = if cfg.dsp_rmspower {
            cfg.dsp_gain.apply(last_input_rms)
        } else {
            0.0
        };

        self.held = HeldTickState {
            raw_input_rms: last_raw_input_rms,
            input_rms: last_input_rms,
            brms: last_brms,
            levels: last_levels,
            ctl: last_ctl,
            kick_gate: last_kick.0,
            kick_trig: last_kick.1,
            snare_gate: last_snare.0,
            snare_trig: last_snare.1,
            rythm_gate: last_rythm.0,
            rythm_trig: last_rythm.1,
            centroid: last_centroid,
            fms: last_fms,
            sms: last_sms,
            flux_norm: last_flux_norm,
            detect_val: last_detect_val,
            detect_thr: last_detect_thr,
            beat_phase,
            bpm,
            bpm_confidence,
            silenced: last_silenced,
            kick_bar_pos,
            snare_bar_pos,
        };

        TickOutput {
            raw_input_rms: last_raw_input_rms,
            input_rms: last_input_rms,
            brms: last_brms,
            levels: last_levels,
            ctl: last_ctl,
            kick: (last_kick.0, latch.kick),
            snare: (last_snare.0, latch.snare),
            rythm: (last_rythm.0, latch.rythm),
            kick_env: self.kick_env,
            snare_env: self.snare_env,
            rythm_env: self.rythm_env,
            centroid: last_centroid,
            fms: last_fms,
            sms: last_sms,
            flux: self.spectrum.flux,
            flux_norm: last_flux_norm,
            detect_val: last_detect_val,
            detect_thr: last_detect_thr,
            triggers_kick: (latch.k4, latch.k8, latch.k16),
            triggers_snare: (latch.s4, latch.s8, latch.s16),
            beat_phase,
            bpm,
            bpm_confidence,
            silenced: last_silenced,
            kick_bar_pos,
            snare_bar_pos,
            dsp_rms,
        }
    }
}

/// Ключ параметров фильтров полос: только от них зависят коэффициенты `BiquadCascade`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BandFilterKey {
    bands: Vec<(crate::config::FilterKind, u32, u32, u32)>,
    sample_rate_bits: u32,
}

fn canonical_f32_bits(v: f32) -> u32 {
    if v == 0.0 {
        0
    } else {
        v.to_bits()
    }
}

fn band_filter_key(bands: &[crate::config::BandCfg], sample_rate: f32) -> BandFilterKey {
    BandFilterKey {
        bands: bands
            .iter()
            .take(3)
            .map(|b| {
                (
                    b.kind,
                    canonical_f32_bits(b.cutoff_hz),
                    canonical_f32_bits(b.rolloff_db_oct),
                    canonical_f32_bits(b.resonance),
                )
            })
            .collect(),
        sample_rate_bits: canonical_f32_bits(sample_rate),
    }
}

fn run(shared: Arc<Shared>) {
    let mut sample_rate = 48000.0f32;
    let cfg0 = shared.config.load();

    let (mut audio, mut consumer, sr0, err0) = open_audio(&shared, sample_rate);
    sample_rate = sr0;
    if let Some(e) = err0 {
        shared.metrics.note_engine_error(Some(e));
    }

    warn_incomplete_config(&cfg0);
    let mut pipeline = DspPipeline::new(&cfg0.bands, sample_rate);
    let mut last_cfg_version = shared.config.version();
    let mut last_filter_key = band_filter_key(&cfg0.bands, sample_rate);
    let mut last_det_mode = (cfg0.detection.mode, cfg0.detection.hpss_whitening);
    let mut trigger_state = TriggerState::default();
    let mut frame_id: u64 = 0;

    let mut incoming: Vec<f32> = Vec::with_capacity(8192);

    diag::info("engine", "движок запущен");

    while shared.running.load(Ordering::Acquire) {
        let loop_start = Instant::now();
        let (mut cfg, mut cfg_version) = shared.config.load_with_version();
        let rate = cfg.compute_rate_hz.clamp(30.0, 480.0);
        let dt = 1.0 / rate;
        let deadline = if cfg.osc.phase.sync_timeline {
            shared.timeline.next_compute_deadline(rate)
        } else {
            Instant::now() + std::time::Duration::from_secs_f32(dt)
        };

        if shared.restart_audio.swap(false, Ordering::AcqRel) {
            // Сначала закрываем старый поток, чтобы эксклюзивные драйверы (ALSA hw: / ASIO) не вернули EBUSY.
            drop(audio.take());
            drop(consumer.take());
            let (a, c, sr, err) = open_audio(&shared, sample_rate);
            audio = a;
            consumer = c;
            sample_rate = sr;
            let (rcfg, rver) = shared.config.load_with_version();
            cfg = rcfg;
            cfg_version = rver;
            pipeline.reset_on_audio_restart(&cfg.bands, sample_rate);
            last_filter_key = band_filter_key(&cfg.bands, sample_rate);
            last_det_mode = (cfg.detection.mode, cfg.detection.hpss_whitening);
            last_cfg_version = cfg_version;
            trigger_state = TriggerState::default();
            shared.timeline.reset();
            diag::debug(
                "engine",
                format!("audio restart sr={sample_rate:.0} err={err:?}"),
            );
            shared.metrics.note_engine_error(err);
            diag::info("engine", "аудио перезапущено");
        }

        if cfg_version != last_cfg_version {
            warn_incomplete_config(&cfg);
            let filter_key = band_filter_key(&cfg.bands, sample_rate);
            if filter_key != last_filter_key {
                pipeline.band_bank.redesign(&cfg.bands, sample_rate);
                last_filter_key = filter_key;
                diag::debug("engine", format!("config v{cfg_version}: band_bank redesign"));
            }
            let det_mode = (cfg.detection.mode, cfg.detection.hpss_whitening);
            if det_mode != last_det_mode {
                pipeline.reset_detectors_on_mode_change();
                last_det_mode = det_mode;
                diag::debug("engine", format!("config v{cfg_version}: detector mode/hpss reset"));
            }
            last_cfg_version = cfg_version;
        }

        incoming.clear();
        let ring_occupied = if let Some(cons) = consumer.as_mut() {
            let n = cons.occupied_len();
            while let Some(s) = cons.try_pop() {
                incoming.push(s);
            }
            n
        } else {
            0
        };
        let ring_fill = ring_occupied as f32 / RING_CAP as f32;
        shared.calib_tap.push_if_active(&incoming, sample_rate);

        let out = pipeline.step_tick(&cfg, &incoming, audio.is_some(), sample_rate, dt);

        frame_id += 1;
        let analysis = AnalysisFrame {
            frame_id,
            t_mono: shared.timeline.mono_secs(),
            beat_phase: out.beat_phase,
            bpm: out.bpm,
            levels: out.levels,
            kick: out.kick,
            snare: out.snare,
            rythm: out.rythm,
            centroid: out.centroid,
            fms: out.fms,
            sms: out.sms,
            triggers_kick: out.triggers_kick,
            triggers_snare: out.triggers_snare,
            dsp_rms: out.dsp_rms,
        };

        let snapshot = build_snapshot(&analysis, &cfg, &mut trigger_state);
        let osc_channels = snapshot
            .channels
            .iter()
            .filter(|c| cfg.osc.sends(&c.address))
            .count();
        if !snapshot.pulses.is_empty() && !cfg.osc.phase.immediate_triggers {
            shared.trigger_queue.push(snapshot.pulses.clone());
        }
        shared.osc_out.publish(snapshot);

        let n = pipeline.spectrum.mags.len().min(SPECTRUM_DRAW_BINS);
        let mut metrics = Metrics {
            device_name: audio
                .as_ref()
                .map(|a| a.device_name.clone())
                .unwrap_or_else(|| "-".into()),
            sample_rate,
            raw_input_rms: out.raw_input_rms,
            input_rms: out.input_rms,
            band_levels: out.levels,
            band_rms: out.brms,
            kick: out.kick,
            snare: out.snare,
            rythm: out.rythm,
            kick_env: out.kick_env,
            snare_env: out.snare_env,
            rythm_env: out.rythm_env,
            control: out.ctl,
            centroid: out.centroid,
            fms: out.fms,
            sms: out.sms,
            flux: out.flux,
            detect: out.detect_val,
            detect_thr: out.detect_thr,
            dsp_rms: out.dsp_rms,
            beat_phase: out.beat_phase,
            bpm: out.bpm,
            bpm_confidence: out.bpm_confidence,
            silenced: out.silenced,
            kick_bar_pos: out.kick_bar_pos,
            snare_bar_pos: out.snare_bar_pos,
            compute_frame_id: frame_id,
            spectrum_len: n,
            osc_channels,
            ringbuf_fill: ring_fill,
            compute_dt_ms: loop_start.elapsed().as_secs_f32() * 1000.0,
            ..Default::default()
        };
        if n > 0 {
            metrics.spectrum[..n].copy_from_slice(&pipeline.spectrum.mags[..n]);
        }
        shared.metrics.publish(metrics);

        let now = Instant::now();
        if deadline > now {
            std::thread::sleep(deadline - now);
        }
    }

    diag::info("engine", "движок остановлен");
}

fn resolve_preferred_input(
    input: &crate::config::InputCfg,
    pulse_sources: &[crate::audio::PulseSource],
    loopback_ok: bool,
) -> (Option<String>, Option<String>) {
    if input.prefer_monitor && input.device.is_none() && input.pulse_source.is_none() {
        if let Some(mon) = pulse_sources.iter().find(|s| s.is_monitor) {
            return (None, Some(mon.name.clone()));
        }
        if loopback_ok {
            return (Some(crate::audio::LOOPBACK_PREFIX.to_string()), None);
        }
        return (None, None);
    }
    (input.device.clone(), input.pulse_source.clone())
}

fn open_audio(
    shared: &Arc<Shared>,
    fallback_sr: f32,
) -> (Option<AudioInput>, Option<ringbuf::HeapCons<f32>>, f32, Option<String>) {
    let cfg = shared.config.load();
    let rb = HeapRb::<f32>::new(RING_CAP);
    let (prod, cons) = rb.split();
    if cfg.input.source == Source::File {
        let path = cfg.input.file_path.as_deref().unwrap_or("");
        return match AudioInput::open_file(path, prod) {
            Ok(inp) => {
                let sr = inp.sample_rate;
                (Some(inp), Some(cons), sr, None)
            }
            Err(e) => (None, None, fallback_sr, Some(format!("файл: {e}"))),
        };
    }
    let pulse_sources = if cfg.input.prefer_monitor
        && cfg.input.device.is_none()
        && cfg.input.pulse_source.is_none()
    {
        crate::audio::list_pulse_sources()
    } else {
        Vec::new()
    };
    let (device, pulse_source) = resolve_preferred_input(
        &cfg.input,
        &pulse_sources,
        crate::audio::loopback_supported(),
    );
    match AudioInput::open(
        device.as_deref(),
        pulse_source.as_deref(),
        &cfg.input.channels_pick,
        prod,
    ) {
        Ok(inp) => {
            let sr = inp.sample_rate;
            (Some(inp), Some(cons), sr, None)
        }
        Err(e) => (None, None, fallback_sr, Some(format!("аудио: {e}"))),
    }
}

/// Предел множителя компрессора, ±36 дБ. Без него `ratio` около нуля даёт показатель степени
/// в сотни и `over.powf(...)` уходит в `inf`, после чего NaN расползается по всему DSP.
const MAX_COMP_GAIN: f32 = 64.0;

fn apply_compressor(frame: &mut [f32], cfg: &crate::config::CompressorCfg) {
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

fn preprocess_input_frame(frame: &mut [f32], cfg: &crate::config::Config) -> (f32, f32) {
    if cfg.compressor.enabled {
        apply_compressor(frame, &cfg.compressor.cfg);
    }
    let raw_input_rms = rms_power(frame);
    apply_input_gain(frame, &cfg.input_gain);
    let input_rms = rms_power(frame);
    (raw_input_rms, input_rms)
}

fn apply_input_gain(frame: &mut [f32], g: &crate::config::GainCfg) {
    for s in frame.iter_mut() {
        *s = g.apply(*s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn detector_lookup_returns_configured_entry() {
        let cfg = Config::default();
        let kick = detector_or_disabled(&cfg.detectors, 0, "kick");
        assert_eq!(kick.name, "kick");
        assert_eq!(kick.threshold, cfg.detectors[0].threshold);
    }

    #[test]
    fn detector_lookup_falls_back_when_preset_is_short() {
        // Пресет из RON может содержать меньше трёх детекторов — раньше это была паника.
        let cfg = Config::default();
        let only_kick = &cfg.detectors[..1];
        let snare = detector_or_disabled(only_kick, 1, "snare");
        assert_eq!(snare.name, "snare");
        assert!(!snare.active);
    }

    #[test]
    fn detector_lookup_handles_empty_list() {
        let rythm = detector_or_disabled(&[], 2, "rythm");
        assert!(!rythm.active);
        assert_eq!(rythm.threshold, 1.0);
    }

    #[test]
    fn panic_message_reads_both_payload_shapes() {
        let s: Box<dyn std::any::Any + Send> = Box::new("literal");
        assert_eq!(panic_message(s.as_ref()), "literal");
        let s: Box<dyn std::any::Any + Send> = Box::new(String::from("formatted"));
        assert_eq!(panic_message(s.as_ref()), "formatted");
        let s: Box<dyn std::any::Any + Send> = Box::new(42u8);
        assert_eq!(panic_message(s.as_ref()), "неизвестная причина");
    }

    #[test]
    fn input_gain_is_applied_per_sample() {
        let mut frame = [1.0f32, 2.0];
        apply_input_gain(&mut frame, &crate::config::GainCfg::new(0.0, 2.0, 1.0));
        assert_eq!(frame, [3.0, 5.0]);
    }

    #[test]
    fn compressor_leaves_signal_below_threshold_at_makeup_only() {
        let cfg = crate::config::CompressorCfg { threshold_db: -6.0, ratio: 2.0, makeup_db: 0.0 };
        let mut frame = [0.01f32];
        apply_compressor(&mut frame, &cfg);
        assert!((frame[0] - 0.01).abs() < 1e-6);
    }

    #[test]
    fn compressor_stays_finite_at_degenerate_ratio() {
        // ratio=0 раньше давал inf, который дальше превращался в NaN во всех полосах.
        let cfg = crate::config::CompressorCfg { threshold_db: -20.0, ratio: 0.0, makeup_db: 0.0 };
        let mut frame = [0.9f32];
        apply_compressor(&mut frame, &cfg);
        assert!(frame[0].is_finite());
        assert!(frame[0].abs() <= 0.9 * MAX_COMP_GAIN);
    }

    #[test]
    fn compressor_default_preset_is_unchanged_by_the_clamp() {
        let cfg = crate::config::CompressorCfg::default();
        let mut frame = [0.5f32];
        apply_compressor(&mut frame, &cfg);
        let expected = {
            let thr = 10f32.powf(cfg.threshold_db / 20.0);
            let makeup = 10f32.powf(cfg.makeup_db / 20.0);
            0.5 * (0.5f32 / thr).powf(1.0 / cfg.ratio - 1.0) * makeup
        };
        assert!((frame[0] - expected).abs() < 1e-3, "got {}, want {expected}", frame[0]);
    }

    #[test]
    fn raw_input_rms_is_measured_before_input_gain() {
        let mut cfg = Config::default();
        cfg.compressor.enabled = false;
        cfg.input_gain = crate::config::GainCfg::new(0.0, 4.0, 0.0);
        let mut frame = [0.25f32; 16];
        let (raw_rms, gained_rms) = preprocess_input_frame(&mut frame, &cfg);
        assert!((raw_rms - 0.25).abs() < 1e-6);
        assert!((gained_rms - 1.0).abs() < 1e-6);
    }

    fn sine_hop(freq_hz: f32, sr: f32, amp: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| amp * (2.0 * std::f32::consts::PI * freq_hz * i as f32 / sr).sin())
            .collect()
    }

    #[test]
    fn prepare_hops_keeps_remainder_and_trims_oldest_on_overflow() {
        let mut accum = Vec::new();
        let part1: Vec<f32> = (0..200).map(|i| i as f32).collect();
        assert_eq!(prepare_hops(&mut accum, &part1), 0);
        assert_eq!(accum.len(), 200);

        let part2: Vec<f32> = (200..300).map(|i| i as f32).collect();
        let hops = prepare_hops(&mut accum, &part2);
        assert_eq!(hops, 1);
        accum.drain(..hops * HOP_SIZE);
        assert_eq!(accum.len(), 44);
        assert_eq!(accum[0], 256.0);

        // При переполнении > 8192 обрезаются самые старые сэмплы, а число хопов за тик <= 8.
        accum.clear();
        let big: Vec<f32> = (0..10_000).map(|i| i as f32).collect();
        let hops_big = prepare_hops(&mut accum, &big);
        assert_eq!(accum.len(), MAX_ACCUM_SAMPLES);
        assert_eq!(accum[0], (10_000 - MAX_ACCUM_SAMPLES) as f32);
        assert_eq!(hops_big, MAX_HOPS_PER_TICK);
    }

    #[test]
    fn empty_tick_holds_gate_and_brms_and_resets_single_frame_impulses() {
        let mut cfg = Config::default();
        cfg.compressor.enabled = false;
        cfg.control.enabled = false;
        cfg.detectors[0].threshold = 0.05;
        cfg.detectors[0].trigger_hold_enabled = false;

        let sr = 48_000.0;
        let dt = 1.0 / 120.0;
        let mut pipe = DspPipeline::new(&cfg.bands, sr);

        let loud = sine_hop(80.0, sr, 1.0, HOP_SIZE);
        let out1 = pipe.step_tick(&cfg, &loud, true, sr, dt);
        assert!(out1.brms[0] > 0.05, "expected brms[0] > 0.05, got {}", out1.brms[0]);
        assert_eq!(out1.kick.0, 1.0);
        assert_eq!(out1.kick.1, 1.0);
        assert_eq!(out1.triggers_kick.0, 1.0);

        // Пустой тик при живом аудио: gate/brms держатся, env затухает, однокадровые импульсы -> 0.
        let out2 = pipe.step_tick(&cfg, &[], true, sr, dt);
        assert_eq!(out2.brms[0], out1.brms[0]);
        assert_eq!(out2.input_rms, out1.input_rms);
        assert_eq!(out2.raw_input_rms, out1.raw_input_rms);
        assert_eq!(out2.kick.0, 1.0);
        assert_eq!(out2.kick.1, 0.0);
        assert_eq!(out2.triggers_kick, (0.0, 0.0, 0.0));
        assert!(out2.kick_env < out1.kick_env);

        // Без аудиоустройства всё плавно зануляется.
        let out_no_audio = pipe.step_tick(&cfg, &[], false, sr, dt);
        assert_eq!(out_no_audio.input_rms, 0.0);
        assert_eq!(out_no_audio.brms[0], 0.0);
    }

    #[test]
    fn multi_hop_burst_latches_impulse_from_first_hop() {
        let mut cfg = Config::default();
        cfg.compressor.enabled = false;
        cfg.control.enabled = false;
        cfg.detectors[0].threshold = 0.2;
        cfg.detectors[0].trigger_hold_enabled = false;
        cfg.detectors[1].threshold = 0.2;
        cfg.detectors[1].trigger_hold_enabled = false;

        let sr = 48_000.0;
        let dt = 1.0 / 120.0;
        let mut pipe = DspPipeline::new(&cfg.bands, sr);

        // Первый хоп — удар 80 Гц + 8 кГц, второй и третий — тишина.
        let low = sine_hop(80.0, sr, 1.0, HOP_SIZE);
        let high = sine_hop(8_000.0, sr, 0.5, HOP_SIZE);
        let mut burst: Vec<f32> = low.iter().zip(&high).map(|(a, b)| a + b).collect();
        burst.extend(std::iter::repeat_n(0.0f32, HOP_SIZE * 2));

        let out = pipe.step_tick(&cfg, &burst, true, sr, dt);
        assert_eq!(out.kick.1, 1.0, "kick impulse from hop 1 must be latched");
        assert_eq!(out.snare.1, 1.0, "snare impulse from hop 1 must be latched");
        assert_eq!(out.triggers_kick.0, 1.0, "k4 impulse from hop 1 must be latched");
        assert_eq!(out.triggers_snare.0, 1.0, "s4 impulse from hop 1 must be latched");
        // ВЧ-фильтр 3500 Гц затухает за пару миллисекунд — к 3-му хопу gate уже 0, а импульс сохранён.
        assert_eq!(out.snare.0, 0.0, "latest snare gate on silent hop 3 should be 0");
    }

    #[test]
    fn band_filter_key_ignores_non_filter_changes() {
        let base = Config::default();
        let k0 = band_filter_key(&base.bands, 48_000.0);

        let mut tweaked = base.clone();
        tweaked.osc.port = 9999;
        tweaked.gui_rate_hz = 60.0;
        tweaked.bands[0].gain = 12.3;
        tweaked.bands[1].add = 0.5;
        tweaked.bands[2].threshold = 0.9;
        tweaked.bands[0].pregain = 8.0;
        tweaked.bands[1].smooth_s = 1.5;
        tweaked.bands[2].active = false;
        assert_eq!(band_filter_key(&tweaked.bands, 48_000.0), k0);
    }

    #[test]
    fn band_filter_key_changes_on_filter_or_sample_rate_update() {
        let base = Config::default();
        let k0 = band_filter_key(&base.bands, 48_000.0);

        let mut c1 = base.clone();
        c1.bands[0].cutoff_hz += 10.0;
        assert_ne!(band_filter_key(&c1.bands, 48_000.0), k0);

        let mut c2 = base.clone();
        c2.bands[0].kind = crate::config::FilterKind::HighPass;
        assert_ne!(band_filter_key(&c2.bands, 48_000.0), k0);

        let mut c3 = base.clone();
        c3.bands[1].rolloff_db_oct = 48.0;
        assert_ne!(band_filter_key(&c3.bands, 48_000.0), k0);

        let mut c4 = base.clone();
        c4.bands[2].resonance = 2.5;
        assert_ne!(band_filter_key(&c4.bands, 48_000.0), k0);

        assert_ne!(band_filter_key(&base.bands, 44_100.0), k0);
    }

    #[test]
    fn resolve_preferred_input_picks_pulse_monitor_first() {
        let input = crate::config::InputCfg::default();
        let sources = vec![
            crate::audio::PulseSource {
                name: "alsa_input.mic".into(),
                description: "Mic".into(),
                is_monitor: false,
            },
            crate::audio::PulseSource {
                name: "alsa_output.speakers.monitor".into(),
                description: "Monitor of Speakers".into(),
                is_monitor: true,
            },
        ];
        assert_eq!(
            resolve_preferred_input(&input, &sources, true),
            (None, Some("alsa_output.speakers.monitor".into()))
        );
    }

    #[test]
    fn resolve_preferred_input_falls_back_to_loopback_without_pulse_monitor() {
        let input = crate::config::InputCfg::default();
        let non_monitor = vec![crate::audio::PulseSource {
            name: "alsa_input.mic".into(),
            description: "Mic".into(),
            is_monitor: false,
        }];
        assert_eq!(
            resolve_preferred_input(&input, &non_monitor, true),
            (Some("loopback:".into()), None)
        );
        assert_eq!(resolve_preferred_input(&input, &[], false), (None, None));
    }

    #[test]
    fn resolve_preferred_input_respects_prefer_monitor_false() {
        let input = crate::config::InputCfg {
            prefer_monitor: false,
            ..Default::default()
        };
        let sources = vec![crate::audio::PulseSource {
            name: "alsa_output.speakers.monitor".into(),
            description: "Monitor".into(),
            is_monitor: true,
        }];
        assert_eq!(resolve_preferred_input(&input, &sources, true), (None, None));
    }

    #[test]
    fn resolve_preferred_input_keeps_explicit_device_or_pulse_source() {
        let sources = vec![crate::audio::PulseSource {
            name: "alsa_output.speakers.monitor".into(),
            description: "Monitor".into(),
            is_monitor: true,
        }];

        let with_dev = crate::config::InputCfg {
            device: Some("hw:USB".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_preferred_input(&with_dev, &sources, true),
            (Some("hw:USB".into()), None)
        );

        let with_pulse = crate::config::InputCfg {
            pulse_source: Some("custom.source".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_preferred_input(&with_pulse, &sources, true),
            (None, Some("custom.source".into()))
        );
    }

    #[test]
    fn calibration_applies_to_all_three_detector_modes_in_live_pipeline() {
        use crate::calib::chirp::PreambleStyle;
        use crate::calib::manifest::{CALIB_SAMPLE_RATE, PREAMBLE_DURATION_S};
        use crate::calib::optimizer::{calibrate_from_recording, evaluate_channel, CalibMode};
        use crate::calib::synth::generate_quick_check;

        let (clean, manifest) = generate_quick_check(PreambleStyle::FullTech);
        let sr = CALIB_SAMPLE_RATE;
        let srf = sr as f32;
        // Ослабляем сигнал (-12 дБ) — как тихий возврат с микшера
        let recorded: Vec<f32> = clean.iter().map(|&s| s * 0.25).collect();

        let res = calibrate_from_recording(
            &recorded,
            sr,
            &crate::config::Config::default(),
            CalibMode::MixerLine,
            Some(&manifest),
            std::path::Path::new("calib_tracks"),
        )
        .expect("calibration must succeed");

        let mut cfg = res.calibrated_config;
        // Проверяем, что калибровка заполнила параметры всех трёх режимов
        assert!(cfg.input_gain.gain > 2.5, "input_gain={}", cfg.input_gain.gain);
        assert!(cfg.detection.kick_alpha >= 1.0 && cfg.detection.snare_alpha >= 1.0);
        for &p in &cfg.detection.neural_thresh {
            assert!((0.10..=0.95).contains(&p), "bad neural_thresh {p}");
        }

        // Прогоняем настоящий DspPipeline::step_tick в каждом из 3 режимов подряд на одном пайплайне
        let mut pipe = DspPipeline::new(&cfg.bands, srf);
        let hop_dt = HOP_SIZE as f32 / srf;
        for d in &mut cfg.detectors {
            d.trigger_hold_enabled = false;
        }

        for mode in [
            DetectorMode::ClassicRms,
            DetectorMode::TransientSuperFlux,
            DetectorMode::NeuralTcn,
        ] {
            cfg.detection.mode = mode;
            pipe.reset_detectors_on_mode_change();
            pipe.band_bank.redesign(&cfg.bands, srf);
            pipe.controller = Controller::default();
            pipe.accum.clear();

            let mut k_hits = Vec::new();
            let mut s_hits = Vec::new();
            for (h, chunk) in recorded.chunks_exact(HOP_SIZE).enumerate() {
                let out = pipe.step_tick(&cfg, chunk, true, srf, hop_dt);
                let rel_t = (h as f32 + 0.5) * hop_dt - PREAMBLE_DURATION_S;
                if rel_t >= -0.05 && rel_t <= manifest.body_duration_s + 0.05 {
                    if out.kick.1 > 0.5 {
                        k_hits.push(rel_t);
                    }
                    if out.snare.1 > 0.5 {
                        s_hits.push(rel_t);
                    }
                }
            }

            let ks = evaluate_channel(&k_hits, &manifest.kicks, &manifest.traps, &[]);
            let ss = evaluate_channel(&s_hits, &manifest.snares, &manifest.traps, &[]);

            // Сравниваем живой DspPipeline напрямую с симулятором калибровки — они должны совпадать!
            let sim_feats = crate::calib::sim::extract_hop_features(&recorded, srf, &cfg);
            let sim = crate::calib::sim::simulate_detectors(&sim_feats, srf, &cfg);
            let to_rel = |ts: &[f32]| -> Vec<f32> {
                ts.iter()
                    .map(|&t| t - PREAMBLE_DURATION_S)
                    .filter(|&t| t >= -0.05 && t <= manifest.body_duration_s + 0.05)
                    .collect()
            };
            let sim_ks = evaluate_channel(&to_rel(&sim.kick_times), &manifest.kicks, &manifest.traps, &[]);
            let sim_ss = evaluate_channel(&to_rel(&sim.snare_times), &manifest.snares, &manifest.traps, &[]);

            assert!(
                (ks.f_beta - sim_ks.f_beta).abs() <= 0.03,
                "{mode:?} kick mismatch: live={:.2} vs sim={:.2}",
                ks.f_beta,
                sim_ks.f_beta
            );
            assert!(
                (ss.f_beta - sim_ss.f_beta).abs() <= 0.03,
                "{mode:?} snare mismatch: live={:.2} vs sim={:.2}",
                ss.f_beta,
                sim_ss.f_beta
            );
            assert!(
                ks.f_beta >= 0.90,
                "{mode:?} kick F too low in live DspPipeline: {:.2}",
                ks.f_beta
            );
            assert!(
                ss.f_beta >= 0.70,
                "{mode:?} snare F too low in live DspPipeline: {:.2}",
                ss.f_beta
            );
        }
    }
}
