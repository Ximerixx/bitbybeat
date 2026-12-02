//! Пайплайн «запекания» (`Bake Pipeline`): превращает любой любимый трек (.mp3/.flac/.wav)
//! в готовый калибровочный пак (`calib_tracks/<slug>.wav` + `<slug>.cal.ron` + `<slug>.labels.txt`).
//!
//! Оффлайн-аннотатор использует FFT=2048, HOP=128 (2.67 мс), лог-сжатый SuperFlux с
//! двухсторонней скользящей медианой (lookahead!) и Spectral Flatness для точного отделения
//! бочки, рабочего барабана и зон-ловушек.

use super::chirp::{generate_preamble, generate_tail, PreambleStyle};
use super::manifest::{
    track_id_from_slug, CalibManifest, SectionRole, TrackEvent, TrackKind, TrackSection, TrapKind,
    TrapZone, CALIB_SAMPLE_RATE, CALIB_SCHEMA_VERSION, PREAMBLE_DURATION_S,
    TAIL_CHIRP_OFFSET_FROM_BODY_END_S,
};
use super::sim::{compute_reference_profile, percentile};
use super::wav_io::{load_audio_mono_48k, write_wav_16bit_stereo_from_mono};
use anyhow::{bail, Context, Result};
use realfft::RealFftPlanner;
use std::f32::consts::PI;
use std::path::{Path, PathBuf};

const ANNOT_FFT: usize = 2048;
const ANNOT_HOP: usize = 128; // 2.667 мс при 48 кГц

#[derive(Clone, Debug)]
pub struct BakeOptions {
    pub input_path: PathBuf,
    pub output_dir: PathBuf,
    /// Необязательное имя/slug; если None — строится из имени файла.
    pub slug: Option<String>,
    /// Начало вырезки (сек). Если None — автопоиск самого выразительного 32-сек фрагмента.
    pub start_s: Option<f32>,
    /// Длительность музыкального тела (сек, по умолчанию 32.0 с).
    pub duration_s: f32,
    pub preamble_style: PreambleStyle,
    /// Опциональный файл ручных меток Audacity/Reaper (`t0\tt1\tLABEL`) вместо авто-разметки.
    pub labels_path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct BakeResult {
    pub wav_path: PathBuf,
    pub manifest_path: PathBuf,
    pub labels_path: PathBuf,
    pub manifest: CalibManifest,
    pub chosen_start_s: f32,
}

/// Безопасный ASCII/UTF-8 slug для имени файлов.
pub fn slugify_filename(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("custom_track");
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep && !out.is_empty() {
            out.push('_');
            prev_sep = true;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "custom_track".into()
    } else {
        trimmed
    }
}

/// Автопоиск лучшего окна длительностью `dur_s` в полном треке:
/// ищет фрагмент с высоким динамическим контрастом (яма/куплет -> мощный дроп) и хорошей энергией.
pub fn find_best_excerpt_start(mono: &[f32], sr: u32, dur_s: f32) -> f32 {
    let total_s = mono.len() as f32 / sr as f32;
    if total_s <= dur_s + 2.0 {
        return 0.0;
    }
    // Считаем секундные RMS
    let sec_n = sr as usize;
    let n_secs = mono.len() / sec_n;
    let sec_rms: Vec<f32> = (0..n_secs)
        .map(|s| crate::dsp::rms_power(&mono[s * sec_n..(s + 1) * sec_n]))
        .collect();
    let global_p80 = percentile(&sec_rms, 0.80).max(1e-4);

    let win = (dur_s.round() as usize).clamp(10.min(n_secs.max(1)), n_secs.max(1));
    let mut best_start = 0usize;
    let mut best_score = -1.0f32;

    // Не начинаем с последних 5 секунд и стараемся избегать совсем пустого начала
    let max_start = n_secs.saturating_sub(win);
    for s in 0..=max_start {
        let slice = &sec_rms[s..s + win];
        let p15 = percentile(slice, 0.15);
        let p50 = percentile(slice, 0.50);
        let p85 = percentile(slice, 0.85);
        // Отсекаем совсем тихие интро/аутро: в окне должен быть настоящий плотный участок.
        if p85 < global_p80 * 0.72 || p50 < global_p80 * 0.35 {
            continue;
        }
        let loud_ratio = (p85 / global_p80).clamp(0.0, 1.25);
        // Идеальный контраст для калибровки адаптива: тихая часть в 2..4 раза тише громкой (contrast ~0.45..0.75)
        let contrast = ((p85 - p15) / p85.max(1e-4)).clamp(0.0, 0.85);
        let first_half = percentile(&slice[..win / 2], 0.65);
        let second_half = percentile(&slice[win / 2..], 0.80);
        let drop_bonus = if second_half > first_half * 1.12 { 0.18 } else { 0.0 };
        // Лёгкий приоритет центральной части трека (не самые первые 8 сек и не самый хвост)
        let edge_penalty = if s < 10 || s + win + 10 > n_secs { 0.15 } else { 0.0 };
        let silent_frac = slice.iter().filter(|&&v| v < global_p80 * 0.12).count() as f32 / win as f32;
        let score = loud_ratio * 0.65 + contrast * 0.55 + drop_bonus - silent_frac * 1.2 - edge_penalty;
        if score > best_score {
            best_score = score;
            best_start = s;
        }
    }
    best_start as f32
}

/// Нормализовать фрагмент к целевому RMS (`~0.20` = `-14 dBFS` эквивалент) с мягким лимитером `-1 dBFS`.
fn normalize_excerpt(body: &mut [f32], sr: u32) {
    let cur_rms = crate::dsp::rms_power(body);
    if cur_rms > 1e-5 {
        let gain = (0.20 / cur_rms).clamp(0.2, 6.0);
        for s in body.iter_mut() {
            *s *= gain;
        }
    }
    // Мягкий пиковый лимитер на 0.90 (-0.9 dBFS)
    let peak = body.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
    if peak > 0.90 {
        let scale = 0.90 / peak;
        for s in body.iter_mut() {
            *s *= scale;
        }
    }
    // Короткий fade-in / fade-out по 45 мс
    let fade = ((0.045 * sr as f32) as usize).min(body.len() / 4);
    for i in 0..fade {
        let w = i as f32 / fade.max(1) as f32;
        body[i] *= w;
        let tail_idx = body.len() - 1 - i;
        body[tail_idx] *= w;
    }
}

/// Пик-пикинг по ODF с двухсторонней скользящей медианой (zero-phase lookahead в оффлайне!).
/// `time_offset_s` компенсирует положение окна Ханна (`~0.75 * ANNOT_FFT / sr`), чтобы метка
/// совпадала с физическим фронтом атаки сигнала с точностью ±2 мс.
fn pick_peaks_bidirectional(
    odf: &[f32],
    hop_s: f32,
    time_offset_s: f32,
    half_win_s: f32,
    alpha: f32,
    floor_frac: f32,
    min_ioi_s: f32,
) -> Vec<TrackEvent> {
    if odf.len() < 5 {
        return Vec::new();
    }
    let hw = (half_win_s / hop_s).round().max(4.0) as usize;
    let p98 = percentile(odf, 0.98).max(1e-6);
    let abs_floor = p98 * floor_frac;

    let mut median_buf = Vec::with_capacity(hw * 2 + 1);
    let mut thr = vec![0.0f32; odf.len()];
    for (i, slot) in thr.iter_mut().enumerate() {
        let lo = i.saturating_sub(hw);
        let hi = (i + hw + 1).min(odf.len());
        median_buf.clear();
        median_buf.extend_from_slice(&odf[lo..hi]);
        median_buf.sort_by(f32::total_cmp);
        let med = median_buf[median_buf.len() / 2];
        *slot = (med * alpha + abs_floor).max(abs_floor);
    }

    let mut events = Vec::new();
    let mut last_t = -10.0f32;
    for i in 2..odf.len().saturating_sub(2) {
        let v = odf[i];
        if v <= thr[i] {
            continue;
        }
        // Локальный максимум в окрестности ±2 хопа
        if v >= odf[i - 1] && v >= odf[i - 2] && v > odf[i + 1] && v >= odf[i + 2] {
            let t = i as f32 * hop_s + time_offset_s;
            if t - last_t >= min_ioi_s {
                let ratio = (v / thr[i].max(1e-6)).clamp(1.0, 4.0);
                let weight = if ratio >= 1.45 { 1.0 } else { 0.6 };
                events.push(TrackEvent { t, weight });
                last_t = t;
            }
        }
    }
    events
}

/// Результат автоматической разметки чистого музыкального тела.
pub struct CleanAnnotations {
    pub kicks: Vec<TrackEvent>,
    pub snares: Vec<TrackEvent>,
    pub rythms: Vec<TrackEvent>,
    pub traps: Vec<TrapZone>,
    pub sections: Vec<TrackSection>,
}

/// Двухпроходный высокоточный оффлайн-аннотатор чистого музыкального фрагмента.
pub fn annotate_clean_music(body: &[f32], sr: u32) -> CleanAnnotations {
    let srf = sr as f32;
    let hop_s = ANNOT_HOP as f32 / srf;
    let n_frames = body.len().saturating_sub(ANNOT_FFT) / ANNOT_HOP;
    if n_frames < 16 {
        return CleanAnnotations {
            kicks: Vec::new(),
            snares: Vec::new(),
            rythms: Vec::new(),
            traps: Vec::new(),
            sections: Vec::new(),
        };
    }

    let mut planner = RealFftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(ANNOT_FFT);
    let win: Vec<f32> = (0..ANNOT_FFT)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / ANNOT_FFT as f32).cos())
        .collect();

    let n_bins = ANNOT_FFT / 2 + 1;
    let bin_hz = srf / ANNOT_FFT as f32;
    let bin_of = |hz: f32| ((hz / bin_hz).round() as usize).clamp(1, n_bins - 1);

    let b_kick = (bin_of(40.0), bin_of(135.0));
    let b_snare_body = (bin_of(170.0), bin_of(420.0));
    let b_snare_snap = (bin_of(1400.0), bin_of(5800.0));
    let b_hihat = (bin_of(7500.0), bin_of(15_500.0));
    let b_mid = (bin_of(300.0), bin_of(2000.0));

    let mut scratch_in = vec![0.0f32; ANNOT_FFT];
    let mut scratch_out = fft.make_output_vec();
    let mut prev_log = vec![0.0f32; n_bins];
    let mut cur_log = vec![0.0f32; n_bins];
    let mut cur_mag = vec![0.0f32; n_bins];

    let mut kick_sf_raw = vec![0.0f32; n_frames];
    let mut snare_sf_raw = vec![0.0f32; n_frames];
    let mut rythm_odf = vec![0.0f32; n_frames];
    let mut low_e_trace = vec![0.0f32; n_frames];
    let mut mid_e_trace = vec![0.0f32; n_frames];
    let mut snap_e_trace = vec![0.0f32; n_frames];
    let mut hat_e_trace = vec![0.0f32; n_frames];
    let mut frame_rms = vec![0.0f32; n_frames];

    for f in 0..n_frames {
        let off = f * ANNOT_HOP;
        for i in 0..ANNOT_FFT {
            scratch_in[i] = body[off + i] * win[i];
        }
        frame_rms[f] = crate::dsp::rms_power(&body[off..off + ANNOT_HOP]);
        let _ = fft.process(&mut scratch_in, &mut scratch_out);

        for (k, c) in scratch_out.iter().enumerate() {
            let m = c.norm();
            cur_mag[k] = m;
            // Умеренная лог-компрессия (gamma = 6), чтобы тихий гул не догонял реальные удары
            cur_log[k] = (1.0 + 6.0 * m).ln();
        }

        // SuperFlux: max-фильтр ±1 бин по предыдущему кадру (гасит вибрато/pitch-bend)
        let superflux = |lo: usize, hi: usize| -> f32 {
            let mut s = 0.0f32;
            for k in lo..=hi {
                let m_prev = prev_log[k.saturating_sub(1)]
                    .max(prev_log[k])
                    .max(prev_log[(k + 1).min(n_bins - 1)]);
                let d = cur_log[k] - m_prev;
                if d > 0.0 {
                    s += d;
                }
            }
            s / (hi - lo + 1) as f32
        };

        let sf_kick = superflux(b_kick.0, b_kick.1);
        let sf_sbody = superflux(b_snare_body.0, b_snare_body.1);
        let sf_ssnap = superflux(b_snare_snap.0, b_snare_snap.1);
        let sf_full = superflux(bin_of(45.0), bin_of(12_000.0));

        // Spectral Flatness (Wiener entropy) в зоне пружины малого барабана 1.4..5.8 кГц
        let mut ln_sum = 0.0f32;
        let mut lin_sum = 0.0f32;
        let cnt = (b_snare_snap.1 - b_snare_snap.0 + 1) as f32;
        for &m in &cur_mag[b_snare_snap.0..=b_snare_snap.1] {
            ln_sum += (m + 1e-6).ln();
            lin_sum += m + 1e-6;
        }
        let sfm = ((ln_sum / cnt).exp() / (lin_sum / cnt)).clamp(0.0, 1.0);

        let e_low: f32 = cur_mag[b_kick.0..=b_kick.1].iter().sum::<f32>() / (b_kick.1 - b_kick.0 + 1) as f32;
        let e_mid: f32 = cur_mag[b_mid.0..=b_mid.1].iter().sum::<f32>() / (b_mid.1 - b_mid.0 + 1) as f32;
        let e_snap: f32 = cur_mag[b_snare_snap.0..=b_snare_snap.1].iter().sum::<f32>() / cnt;
        let e_hat: f32 = cur_mag[b_hihat.0..=b_hihat.1].iter().sum::<f32>() / (b_hihat.1 - b_hihat.0 + 1) as f32;

        // Kick: всплеск 40..135 Гц с отстройкой от середины
        kick_sf_raw[f] = sf_kick * (e_low / (e_low + e_mid * 0.40 + 1e-4));

        // Snare: всплеск пружины * Spectral Flatness + тело, с подавлением чистых хай-хэтов
        let hat_penalty = (e_snap / (e_snap + e_hat * 0.85 + 1e-4)).clamp(0.15, 1.0);
        snare_sf_raw[f] = (sf_ssnap * (0.35 + 0.65 * sfm) + 0.40 * sf_sbody) * hat_penalty;

        rythm_odf[f] = sf_full;
        low_e_trace[f] = e_low;
        mid_e_trace[f] = e_mid;
        snap_e_trace[f] = e_snap;
        hat_e_trace[f] = e_hat;

        prev_log.copy_from_slice(&cur_log);
    }

    // Взвешиваем ODF на реальную относительную энергию полосы (чтобы тихое интро/фон не давали ложных ударов)
    let low_p92 = percentile(&low_e_trace, 0.92).max(1e-4);
    let snap_p92 = percentile(&snap_e_trace, 0.92).max(1e-4);
    let kick_odf: Vec<f32> = kick_sf_raw
        .iter()
        .zip(&low_e_trace)
        .map(|(&sf, &e)| sf * (e / low_p92).clamp(0.0, 1.5))
        .collect();
    let snare_odf: Vec<f32> = snare_sf_raw
        .iter()
        .zip(&snap_e_trace)
        .map(|(&sf, &e)| sf * (e / snap_p92).clamp(0.0, 1.5))
        .collect();

    // Пик производной SuperFlux в 2048-сэмпловом окне Ханна приходится на ~0.75 длины окна
    // (+32.0 мс @ 48 кГц) — компенсируем, чтобы разметка совпадала с физическим фронтом атаки.
    let onset_offset_s = (0.75 * ANNOT_FFT as f32) / srf;
    let kicks = pick_peaks_bidirectional(&kick_odf, hop_s, onset_offset_s, 0.50, 2.7, 0.30, 0.21);
    let snares = pick_peaks_bidirectional(&snare_odf, hop_s, onset_offset_s, 0.50, 2.8, 0.30, 0.22);
    let rythms = pick_peaks_bidirectional(&rythm_odf, hop_s, onset_offset_s, 0.45, 2.2, 0.26, 0.14);

    // Определение секций громкости (QuietBreak vs LoudDrop) окнами по 2.0 с
    let body_dur_s = body.len() as f32 / srf;
    let sec_len = 2.0f32;
    let n_blocks = (body_dur_s / sec_len).ceil() as usize;
    let mut blk_rms = Vec::with_capacity(n_blocks);
    for b in 0..n_blocks {
        let i0 = (b as f32 * sec_len * srf) as usize;
        let i1 = (((b + 1) as f32 * sec_len * srf) as usize).min(body.len());
        blk_rms.push(crate::dsp::rms_power(&body[i0..i1]));
    }
    let rms_split = percentile(&blk_rms, 0.45) * 0.92;
    let mut sections: Vec<TrackSection> = Vec::new();
    for (b, &r) in blk_rms.iter().enumerate() {
        let t0 = b as f32 * sec_len;
        let t1 = ((b + 1) as f32 * sec_len).min(body_dur_s);
        let role = if r < rms_split {
            SectionRole::QuietBreak
        } else {
            SectionRole::LoudDrop
        };
        if let Some(last) = sections.last_mut() {
            if last.role == role {
                last.t1 = t1;
                last.ref_rms = 0.5 * (last.ref_rms + r);
                continue;
            }
        }
        sections.push(TrackSection {
            t0,
            t1,
            role,
            ref_rms: r,
        });
    }

    // Автоматический поиск зон-ловушек (участки >= 0.8 с без киков/снейров, но с живым звуком)
    let mut traps = Vec::new();
    let low_p60 = percentile(&low_e_trace, 0.60);
    let hat_p60 = percentile(&hat_e_trace, 0.60);
    let mid_p50 = percentile(&mid_e_trace, 0.50);

    // 1. Зоны длинного баса между киками (SustainedSubBass)
    for w in kicks.windows(2) {
        if w[1].t - w[0].t >= 0.65 {
            let z0 = w[0].t + 0.14;
            let z1 = w[1].t - 0.08;
            let f0 = ((z0 / hop_s) as usize).min(n_frames - 1);
            let f1 = ((z1 / hop_s) as usize).min(n_frames);
            if f1 > f0 {
                let mean_low = low_e_trace[f0..f1].iter().sum::<f32>() / (f1 - f0) as f32;
                if mean_low > low_p60 * 0.75 {
                    traps.push(TrapZone {
                        t0: z0,
                        t1: z1,
                        kind: TrapKind::SustainedSubBass,
                    });
                }
            }
        }
    }

    // 2. Зоны хай-хэтов между снейрами (HiHatRollNoSnare)
    for w in snares.windows(2) {
        if w[1].t - w[0].t >= 0.75 {
            let z0 = w[0].t + 0.14;
            let z1 = w[1].t - 0.08;
            let f0 = ((z0 / hop_s) as usize).min(n_frames - 1);
            let f1 = ((z1 / hop_s) as usize).min(n_frames);
            if f1 > f0 {
                let mean_hat = hat_e_trace[f0..f1].iter().sum::<f32>() / (f1 - f0) as f32;
                if mean_hat > hat_p60 * 0.80 {
                    traps.push(TrapZone {
                        t0: z0,
                        t1: z1,
                        kind: TrapKind::HiHatRollNoSnare,
                    });
                }
            }
        }
    }

    // 3. Ямы без кика и снейра >= 1.5 с, но с мелодией (LoudMelodicBreak)
    let mut t_cur = 0.0f32;
    while t_cur + 1.5 <= body_dur_s {
        let t_end = (t_cur + 1.5).min(body_dur_s);
        let has_hit = kicks.iter().any(|e| e.t >= t_cur && e.t <= t_end)
            || snares.iter().any(|e| e.t >= t_cur && e.t <= t_end);
        if !has_hit {
            let f0 = ((t_cur / hop_s) as usize).min(n_frames - 1);
            let f1 = ((t_end / hop_s) as usize).min(n_frames);
            let mean_mid = mid_e_trace[f0..f1].iter().sum::<f32>() / (f1 - f0).max(1) as f32;
            if mean_mid > mid_p50 * 0.45 {
                traps.push(TrapZone {
                    t0: t_cur + 0.1,
                    t1: t_end - 0.1,
                    kind: TrapKind::LoudMelodicBreak,
                });
            }
        }
        t_cur += 1.5;
    }

    CleanAnnotations {
        kicks,
        snares,
        rythms,
        traps,
        sections,
    }
}

/// Экспортировать метки в формат Audacity/Reaper (`t0\tt1\tLABEL`, относительно начала WAV с преамбулой).
pub fn export_audacity_labels(path: &Path, manifest: &CalibManifest) -> Result<()> {
    let off = manifest.preamble_body_offset_s;
    let mut lines = Vec::new();
    lines.push(format!("{:.4}\t{:.4}\tPREAMBLE_END", off, off));
    for e in &manifest.kicks {
        let t = off + e.t;
        lines.push(format!("{t:.4}\t{t:.4}\tK"));
    }
    for e in &manifest.snares {
        let t = off + e.t;
        lines.push(format!("{t:.4}\t{t:.4}\tS"));
    }
    for z in &manifest.traps {
        let lbl = match z.kind {
            TrapKind::SustainedSubBass => "TRAP_BASS",
            TrapKind::HiHatRollNoSnare => "TRAP_HAT",
            TrapKind::LoudMelodicBreak => "TRAP_BREAK",
            TrapKind::Silence => "TRAP_SILENCE",
        };
        lines.push(format!("{:.4}\t{:.4}\t{lbl}", off + z.t0, off + z.t1));
    }
    std::fs::write(path, lines.join("\n") + "\n")
        .with_context(|| format!("запись меток {}", path.display()))?;
    Ok(())
}

/// Ручные метки из файла Audacity/Reaper.
pub struct ImportedLabels {
    pub kicks: Vec<TrackEvent>,
    pub snares: Vec<TrackEvent>,
    pub rythms: Vec<TrackEvent>,
    pub traps: Vec<TrapZone>,
}

/// Прочитать файл ручных меток Audacity/Reaper (`K`, `S`, `R`, `TRAP_BASS`, `TRAP_HAT`, `TRAP_BREAK`).
/// Времена могут быть как относительно начала тела (`0..dur`), так и относительно начала WAV (если есть `PREAMBLE_END`).
pub fn import_audacity_labels(path: &Path) -> Result<ImportedLabels> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("чтение меток {}", path.display()))?;
    let mut preamble_shift = 0.0f32;
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3 && parts[2].eq_ignore_ascii_case("PREAMBLE_END") {
            preamble_shift = parts[0].parse::<f32>().unwrap_or(0.0);
        }
    }

    let mut kicks = Vec::new();
    let mut snares = Vec::new();
    let mut rythms = Vec::new();
    let mut traps = Vec::new();

    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let Ok(t0_raw) = parts[0].parse::<f32>() else { continue };
        let Ok(t1_raw) = parts[1].parse::<f32>() else { continue };
        let t0 = (t0_raw - preamble_shift).max(0.0);
        let t1 = (t1_raw - preamble_shift).max(t0);
        match parts[2].to_ascii_uppercase().as_str() {
            "K" | "KICK" => {
                kicks.push(TrackEvent { t: t0, weight: 1.0 });
                rythms.push(TrackEvent { t: t0, weight: 1.0 });
            }
            "S" | "SNARE" => {
                snares.push(TrackEvent { t: t0, weight: 1.0 });
                rythms.push(TrackEvent { t: t0, weight: 1.0 });
            }
            "R" | "RYTHM" | "RHYTHM" => {
                rythms.push(TrackEvent { t: t0, weight: 1.0 });
            }
            "TRAP_BASS" => traps.push(TrapZone { t0, t1, kind: TrapKind::SustainedSubBass }),
            "TRAP_HAT" => traps.push(TrapZone { t0, t1, kind: TrapKind::HiHatRollNoSnare }),
            "TRAP_BREAK" => traps.push(TrapZone { t0, t1, kind: TrapKind::LoudMelodicBreak }),
            "TRAP_SILENCE" => traps.push(TrapZone { t0, t1, kind: TrapKind::Silence }),
            _ => {}
        }
    }
    Ok(ImportedLabels {
        kicks,
        snares,
        rythms,
        traps,
    })
}

/// Запечь произвольный музыкальный файл в калибровочный пак (`.wav` + `.cal.ron` + `.labels.txt`).
pub fn bake_custom_track(opts: &BakeOptions) -> Result<BakeResult> {
    let sr = CALIB_SAMPLE_RATE;
    let srf = sr as f32;
    let full_mono = load_audio_mono_48k(&opts.input_path)?;
    if full_mono.len() < sr as usize * 8 {
        bail!("исходный файл слишком короткий (< 8 сек)");
    }

    let dur_s = opts.duration_s.clamp(10.0, 60.0);
    let chosen_start_s = opts
        .start_s
        .unwrap_or_else(|| find_best_excerpt_start(&full_mono, sr, dur_s));
    let i0 = ((chosen_start_s * srf).round() as usize).min(full_mono.len().saturating_sub(sr as usize * 8));
    let i1 = (i0 + (dur_s * srf).round() as usize).min(full_mono.len());
    let mut body = full_mono[i0..i1].to_vec();
    let actual_dur_s = body.len() as f32 / srf;

    normalize_excerpt(&mut body, sr);
    let ref_profile = compute_reference_profile(&body, sr);

    let annot = if let Some(lp) = &opts.labels_path {
        let imp = import_audacity_labels(lp)?;
        let auto = annotate_clean_music(&body, sr);
        CleanAnnotations {
            kicks: imp.kicks,
            snares: imp.snares,
            rythms: imp.rythms,
            traps: imp.traps,
            sections: auto.sections,
        }
    } else {
        annotate_clean_music(&body, sr)
    };
    let CleanAnnotations {
        kicks,
        snares,
        rythms,
        traps,
        sections,
    } = annot;

    let slug = opts
        .slug
        .clone()
        .unwrap_or_else(|| slugify_filename(&opts.input_path));
    let track_id = track_id_from_slug(&slug);
    let title = opts
        .input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&slug)
        .to_string();

    let manifest = CalibManifest {
        schema_version: CALIB_SCHEMA_VERSION,
        track_id,
        title: format!("{title} ({:.0}s @ {:.0}s)", actual_dur_s, chosen_start_s),
        kind: TrackKind::MusicBaked,
        sample_rate: sr,
        preamble_body_offset_s: PREAMBLE_DURATION_S,
        body_duration_s: actual_dur_s,
        tail_chirp_offset_s: PREAMBLE_DURATION_S + actual_dur_s + TAIL_CHIRP_OFFSET_FROM_BODY_END_S,
        kicks,
        snares,
        rythms,
        traps,
        sections,
        ref_profile,
    };

    let mut assembled = generate_preamble(track_id, opts.preamble_style);
    assembled.extend_from_slice(&body);
    assembled.extend_from_slice(&generate_tail(opts.preamble_style));

    std::fs::create_dir_all(&opts.output_dir)?;
    let wav_path = opts.output_dir.join(format!("{slug}.wav"));
    let manifest_path = opts.output_dir.join(format!("{slug}.cal.ron"));
    let labels_path = opts.output_dir.join(format!("{slug}.labels.txt"));

    write_wav_16bit_stereo_from_mono(&wav_path, &assembled, sr)?;
    manifest.save_ron(&manifest_path)?;
    export_audacity_labels(&labels_path, &manifest)?;

    Ok(BakeResult {
        wav_path,
        manifest_path,
        labels_path,
        manifest,
        chosen_start_s,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calib::synth::generate_quick_check;

    #[test]
    fn bake_annotator_timestamps_align_with_ground_truth() {
        let (clean, manifest) = generate_quick_check(PreambleStyle::FullTech);
        let sr = CALIB_SAMPLE_RATE;
        let body_start = (PREAMBLE_DURATION_S * sr as f32) as usize;
        let body_len = (manifest.body_duration_s * sr as f32) as usize;
        let body = &clean[body_start..(body_start + body_len).min(clean.len())];
        let annot = annotate_clean_music(body, sr);

        let median_err_ms = |evs: &[TrackEvent], anns: &[TrackEvent]| -> f32 {
            let mut dts: Vec<f32> = evs
                .iter()
                .filter_map(|ev| {
                    anns.iter()
                        .min_by(|a, b| (a.t - ev.t).abs().total_cmp(&(b.t - ev.t).abs()))
                        .map(|best| (best.t - ev.t) * 1000.0)
                        .filter(|dt| dt.abs() < 60.0)
                })
                .collect();
            dts.sort_by(f32::total_cmp);
            assert!(
                dts.len() * 4 >= evs.len() * 3,
                "too few matched events: {}/{}",
                dts.len(),
                evs.len()
            );
            dts[dts.len() / 2]
        };

        let kick_err = median_err_ms(&manifest.kicks, &annot.kicks);
        let snare_err = median_err_ms(&manifest.snares, &annot.snares);
        assert!(
            kick_err.abs() <= 8.0,
            "kick annotator timestamp offset too large: {kick_err:+.1} ms"
        );
        assert!(
            snare_err.abs() <= 8.0,
            "snare annotator timestamp offset too large: {snare_err:+.1} ms"
        );
    }
}
