//! Два встроенных процедурных калибровочных генератора (0 КБ внешних файлов):
//! 1. `Synth #1: Quick Chain Check` (16.5 с) — инженерный чек на двух уровнях громкости с ловушками.
//! 2. `Synth #2: Musical Stress Etude` (28.5 с) — музыкальный электронный луп 126 BPM (яма -> дроп).

use super::chirp::{generate_preamble, generate_tail, PreambleStyle};
use super::manifest::{
    CalibManifest, SectionRole, TrackEvent, TrackKind, TrackSection, TrapKind, TrapZone,
    CALIB_SAMPLE_RATE, CALIB_SCHEMA_VERSION, PREAMBLE_DURATION_S,
    TAIL_CHIRP_OFFSET_FROM_BODY_END_S, TRACK_ID_SYNTH_ETUDE, TRACK_ID_SYNTH_QUICK,
};
use super::sim::compute_reference_profile;
use std::f32::consts::PI;

/// Добавить синтетический удар бочки (pitch-drop 145->46 Гц + короткий щелчок колотушки ~200 Гц
/// чтобы читался даже на микрофоне ноутбука!).
fn add_kick(buf: &mut [f32], sr: f32, t_s: f32, amp: f32) {
    let start = (t_s * sr).round() as usize;
    let dur_n = (0.20 * sr) as usize;
    let mut phase = 0.0f32;
    let mut click_phase = 0.0f32;
    for i in 0..dur_n {
        let idx = start + i;
        if idx >= buf.len() {
            break;
        }
        let t = i as f32 / sr;
        let freq = 46.0 + 105.0 * (-t / 0.028).exp();
        phase += 2.0 * PI * freq / sr;
        let env = (-t / 0.075).exp() * (t / 0.002).min(1.0);

        // Короткий верхний пинок 190 Гц (читается через HPF 120 Гц и микрофон ноутбука)
        click_phase += 2.0 * PI * 195.0 / sr;
        let click_env = (-t / 0.012).exp();

        buf[idx] += (phase.sin() * env + 0.35 * click_phase.sin() * click_env) * amp;
    }
}

/// Добавить синтетический малый барабан (тело 210 Гц + полосовой шум пружины 2.0..6.5 кГц).
fn add_snare(buf: &mut [f32], sr: f32, t_s: f32, amp: f32, seed: u32) {
    let start = (t_s * sr).round() as usize;
    let dur_n = (0.18 * sr) as usize;
    let mut rng = seed.wrapping_mul(2654435761) | 1;
    let mut hp = crate::dsp::Biquad::design(crate::config::FilterKind::HighPass, sr, 2400.0, 0.707);
    let mut lp = crate::dsp::Biquad::design(crate::config::FilterKind::LowPass, sr, 6800.0, 0.707);
    for i in 0..dur_n {
        let idx = start + i;
        if idx >= buf.len() {
            break;
        }
        let t = i as f32 / sr;
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        let white = ((rng >> 16) as f32 / 32768.0) - 1.0;
        let snap = lp.process(hp.process(white)) * 1.65;
        let body = (2.0 * PI * (195.0 + 40.0 * (-t / 0.015).exp()) * t).sin();
        let body_env = (-t / 0.040).exp();
        let snap_env = (-t / 0.060).exp();
        buf[idx] += (body * body_env * 0.45 + snap * snap_env * 0.95) * amp;
    }
}

/// Добавить закрытый хай-хэт (острый ВЧ 8..15 кГц, короче и тише снейра — ловушка для `snare`!).
fn add_hihat(buf: &mut [f32], sr: f32, t_s: f32, amp: f32, seed: u32) {
    let start = (t_s * sr).round() as usize;
    let dur_n = (0.045 * sr) as usize;
    let mut rng = seed.wrapping_mul(747796405) | 1;
    let mut hp = crate::dsp::Biquad::design(crate::config::FilterKind::HighPass, sr, 7500.0, 0.707);
    for i in 0..dur_n {
        let idx = start + i;
        if idx >= buf.len() {
            break;
        }
        let t = i as f32 / sr;
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        let white = ((rng >> 16) as f32 / 32768.0) - 1.0;
        let h = hp.process(white);
        let env = (-t / 0.012).exp();
        buf[idx] += h * env * amp;
    }
}

/// Добавить сустейн саб-баса (ловушка на залипание `kick`!).
fn add_sub_bass(buf: &mut [f32], sr: f32, t0: f32, dur_s: f32, freq_hz: f32, amp: f32) {
    let start = (t0 * sr).round() as usize;
    let n = (dur_s * sr).round() as usize;
    let fade = (0.04 * sr) as usize;
    for i in 0..n {
        let idx = start + i;
        if idx >= buf.len() {
            break;
        }
        let t = i as f32 / sr;
        let w = if i < fade {
            i as f32 / fade as f32
        } else if i + fade > n {
            (n - i) as f32 / fade as f32
        } else {
            1.0
        };
        let sig = (2.0 * PI * freq_hz * t).sin() + 0.25 * (2.0 * PI * freq_hz * 2.0 * t).sin();
        buf[idx] += sig * w * amp;
    }
}

/// Добавить яркий аккордовый синт-пэд с фильтром (для ямы — ловушка без ударных + раскрытие `centroid`).
fn add_synth_pad(buf: &mut [f32], sr: f32, t0: f32, dur_s: f32, amp: f32) {
    let start = (t0 * sr).round() as usize;
    let n = (dur_s * sr).round() as usize;
    let freqs = [220.0f32, 261.63, 329.63, 440.0, 659.25]; // Am7
    for i in 0..n {
        let idx = start + i;
        if idx >= buf.len() {
            break;
        }
        let t = i as f32 / sr;
        let frac = i as f32 / n.max(1) as f32;
        let env = (frac / 0.08).min(1.0) * ((1.0 - frac) / 0.08).min(1.0);
        // Постепенно добавляем верхние гармоники (как открытие фильтра в яме)
        let bright = 0.2 + 0.8 * frac;
        let mut s = 0.0f32;
        for (k, &f) in freqs.iter().enumerate() {
            let harmonic = if k >= 3 { bright } else { 1.0 };
            s += (2.0 * PI * f * t).sin() * harmonic;
            s += 0.35 * bright * (2.0 * PI * f * 2.0 * t).sin();
        }
        buf[idx] += (s / freqs.len() as f32) * env * amp;
    }
}

fn soft_limit(buf: &mut [f32]) {
    for s in buf.iter_mut() {
        if s.abs() > 0.82 {
            *s = s.signum() * (0.82 + 0.08 * ((s.abs() - 0.82) * 5.0).tanh());
        }
    }
}

/// Сгенерировать `Synth #1: Quick Chain Check` (body 12.0 с, всего 16.5 с).
pub fn generate_quick_check(style: PreambleStyle) -> (Vec<f32>, CalibManifest) {
    let sr = CALIB_SAMPLE_RATE;
    let srf = sr as f32;
    let body_dur_s = 12.0f32;
    let mut body = vec![0.0f32; (body_dur_s * srf) as usize];

    let mut kicks = Vec::new();
    let mut snares = Vec::new();
    let mut rythms = Vec::new();
    let mut traps = Vec::new();

    // ── Секция 1: тихая (-12 dB относит. громкой), 0.0..5.5 с ──
    // 4 изолированных кика (0.2, 0.8, 1.4, 2.0)
    for i in 0..4 {
        let t = 0.20 + i as f32 * 0.60;
        add_kick(&mut body, srf, t, 0.30);
        kicks.push(TrackEvent { t, weight: 1.0 });
        rythms.push(TrackEvent { t, weight: 1.0 });
    }
    // 4 изолированных снейра (2.6, 3.2, 3.8, 4.4)
    for i in 0..4 {
        let t = 2.60 + i as f32 * 0.60;
        add_snare(&mut body, srf, t, 0.32, 10 + i as u32);
        snares.push(TrackEvent { t, weight: 1.0 });
        rythms.push(TrackEvent { t, weight: 1.0 });
    }
    // Ловушка: 4 хай-хэта без снейра (4.75..5.35)
    for i in 0..4 {
        let t = 4.75 + i as f32 * 0.15;
        add_hihat(&mut body, srf, t, 0.14, 50 + i as u32);
    }
    traps.push(TrapZone {
        t0: 4.65,
        t1: 5.45,
        kind: TrapKind::HiHatRollNoSnare,
    });

    // ── Секция 2: громкая (120 BPM = 0.5 с/доля), 5.5..12.0 с ──
    // Ловушка: жирный саб-бас 55 Гц между ударами кика (6.1..7.4 с)
    add_sub_bass(&mut body, srf, 6.12, 0.34, 55.0, 0.24);
    add_sub_bass(&mut body, srf, 6.62, 0.34, 55.0, 0.24);
    add_sub_bass(&mut body, srf, 7.12, 0.34, 55.0, 0.24);
    traps.push(TrapZone {
        t0: 6.12,
        t1: 6.44,
        kind: TrapKind::SustainedSubBass,
    });
    traps.push(TrapZone {
        t0: 7.12,
        t1: 7.44,
        kind: TrapKind::SustainedSubBass,
    });

    // Прямой бит 120 BPM: 5.50 .. 10.50 с (10 долей)
    for beat in 0..10 {
        let t = 5.50 + beat as f32 * 0.50;
        add_kick(&mut body, srf, t, 0.85);
        kicks.push(TrackEvent { t, weight: 1.0 });
        rythms.push(TrackEvent { t, weight: 1.0 });

        if beat % 2 == 1 {
            add_snare(&mut body, srf, t, 0.82, 100 + beat as u32);
            snares.push(TrackEvent { t, weight: 1.0 });
        }
        // Тихие 8-е хай-хэты между ударами
        let t_off = t + 0.25;
        add_hihat(&mut body, srf, t_off, 0.18, 200 + beat as u32);
    }

    // Проверка retrigger_s: быстрая двойка кика (10.70, 10.86) и двойка снейра (11.25, 11.41)
    for &t in &[10.70f32, 10.86] {
        add_kick(&mut body, srf, t, 0.82);
        kicks.push(TrackEvent { t, weight: 0.8 });
        rythms.push(TrackEvent { t, weight: 0.8 });
    }
    for (i, &t) in [11.25f32, 11.41].iter().enumerate() {
        add_snare(&mut body, srf, t, 0.80, 300 + i as u32);
        snares.push(TrackEvent { t, weight: 0.8 });
        rythms.push(TrackEvent { t, weight: 0.8 });
    }

    soft_limit(&mut body);
    let ref_profile = compute_reference_profile(&body, sr);
    let quiet_rms = crate::dsp::rms_power(&body[..(5.5 * srf) as usize]);
    let loud_rms = crate::dsp::rms_power(&body[(5.5 * srf) as usize..]);

    let manifest = CalibManifest {
        schema_version: CALIB_SCHEMA_VERSION,
        track_id: TRACK_ID_SYNTH_QUICK,
        title: "Synth #1: Quick Chain Check (16.5s)".into(),
        kind: TrackKind::SynthQuick,
        sample_rate: sr,
        preamble_body_offset_s: PREAMBLE_DURATION_S,
        body_duration_s: body_dur_s,
        tail_chirp_offset_s: PREAMBLE_DURATION_S + body_dur_s + TAIL_CHIRP_OFFSET_FROM_BODY_END_S,
        kicks,
        snares,
        rythms,
        traps,
        sections: vec![
            TrackSection {
                t0: 0.0,
                t1: 5.5,
                role: SectionRole::QuietBreak,
                ref_rms: quiet_rms,
            },
            TrackSection {
                t0: 5.5,
                t1: 12.0,
                role: SectionRole::LoudDrop,
                ref_rms: loud_rms,
            },
        ],
        ref_profile,
    };

    let mut full = generate_preamble(TRACK_ID_SYNTH_QUICK, style);
    full.extend_from_slice(&body);
    full.extend_from_slice(&generate_tail(style));
    (full, manifest)
}

pub fn quick_check_manifest() -> CalibManifest {
    generate_quick_check(PreambleStyle::FullTech).1
}

/// Сгенерировать `Synth #2: Musical Stress Etude` (body 24.0 с, всего 28.5 с, 126 BPM).
pub fn generate_stress_etude(style: PreambleStyle) -> (Vec<f32>, CalibManifest) {
    let sr = CALIB_SAMPLE_RATE;
    let srf = sr as f32;
    let body_dur_s = 24.0f32;
    let beat_s = 60.0 / 126.0; // 0.47619 с
    let mut body = vec![0.0f32; (body_dur_s * srf) as usize];

    let mut kicks = Vec::new();
    let mut snares = Vec::new();
    let mut rythms = Vec::new();
    let mut traps = Vec::new();

    // ── Секция 1 (0..7.62 с, 16 долей): плотный клубный грув + 808 суб-бас в противоход ──
    for b in 0..16 {
        let t = b as f32 * beat_s;
        add_kick(&mut body, srf, t, 0.85);
        kicks.push(TrackEvent { t, weight: 1.0 });
        rythms.push(TrackEvent { t, weight: 1.0 });

        if b % 2 == 1 {
            add_snare(&mut body, srf, t, 0.80, 1000 + b as u32);
            snares.push(TrackEvent { t, weight: 1.0 });
        }
        // Оффбит-бас
        add_sub_bass(&mut body, srf, t + beat_s * 0.48, beat_s * 0.42, 55.0, 0.22);
        // 16-е тихие хэты
        for sub in 1..4 {
            let th = t + beat_s * (sub as f32 * 0.25);
            add_hihat(&mut body, srf, th, 0.14, 2000 + b as u32 * 4 + sub as u32);
        }
    }
    traps.push(TrapZone {
        t0: 0.20,
        t1: 0.42,
        kind: TrapKind::SustainedSubBass,
    });

    // ── Секция 2 (7.62..14.80 с, ~7.2 с): мелодическая яма (синт без ударных!) ──
    let break_t0 = 16.0 * beat_s;
    let break_dur = 14.0 * beat_s;
    add_synth_pad(&mut body, srf, break_t0, break_dur, 0.34);
    traps.push(TrapZone {
        t0: break_t0 + 0.15,
        t1: break_t0 + break_dur - 0.15,
        kind: TrapKind::LoudMelodicBreak,
    });

    // ── Секция 3 (14.28..16.19 с): короткий снейр-билд 4 доли ──
    let build_t0 = 30.0 * beat_s;
    for i in 0..4 {
        let t = build_t0 + i as f32 * beat_s;
        let amp = 0.45 + 0.12 * i as f32;
        add_snare(&mut body, srf, t, amp, 3000 + i as u32);
        snares.push(TrackEvent { t, weight: 0.8 });
        rythms.push(TrackEvent { t, weight: 0.8 });
    }

    // ── Секция 4 (16.19..23.81 с, 16 долей): мощный дроп (бочка + снейр + пэд) ──
    let drop_t0 = 34.0 * beat_s;
    add_synth_pad(&mut body, srf, drop_t0, 15.0 * beat_s, 0.22);
    for b in 0..16 {
        let t = drop_t0 + b as f32 * beat_s;
        if t + 0.25 >= body_dur_s {
            break;
        }
        add_kick(&mut body, srf, t, 0.90);
        kicks.push(TrackEvent { t, weight: 1.0 });
        rythms.push(TrackEvent { t, weight: 1.0 });

        if b % 2 == 1 {
            add_snare(&mut body, srf, t, 0.88, 4000 + b as u32);
            snares.push(TrackEvent { t, weight: 1.0 });
        }
        add_hihat(&mut body, srf, t + beat_s * 0.5, 0.17, 5000 + b as u32);
    }

    soft_limit(&mut body);
    let ref_profile = compute_reference_profile(&body, sr);
    let i_break0 = (break_t0 * srf) as usize;
    let i_drop0 = (drop_t0 * srf) as usize;

    let manifest = CalibManifest {
        schema_version: CALIB_SCHEMA_VERSION,
        track_id: TRACK_ID_SYNTH_ETUDE,
        title: "Synth #2: Musical Stress Etude 126 BPM (28.5s)".into(),
        kind: TrackKind::SynthEtude,
        sample_rate: sr,
        preamble_body_offset_s: PREAMBLE_DURATION_S,
        body_duration_s: body_dur_s,
        tail_chirp_offset_s: PREAMBLE_DURATION_S + body_dur_s + TAIL_CHIRP_OFFSET_FROM_BODY_END_S,
        kicks,
        snares,
        rythms,
        traps,
        sections: vec![
            TrackSection {
                t0: 0.0,
                t1: break_t0,
                role: SectionRole::LoudDrop,
                ref_rms: crate::dsp::rms_power(&body[..i_break0]),
            },
            TrackSection {
                t0: break_t0,
                t1: drop_t0,
                role: SectionRole::QuietBreak,
                ref_rms: crate::dsp::rms_power(&body[i_break0..i_drop0]),
            },
            TrackSection {
                t0: drop_t0,
                t1: body_dur_s,
                role: SectionRole::LoudDrop,
                ref_rms: crate::dsp::rms_power(&body[i_drop0..]),
            },
        ],
        ref_profile,
    };

    let mut full = generate_preamble(TRACK_ID_SYNTH_ETUDE, style);
    full.extend_from_slice(&body);
    full.extend_from_slice(&generate_tail(style));
    (full, manifest)
}

pub fn stress_etude_manifest() -> CalibManifest {
    generate_stress_etude(PreambleStyle::FullTech).1
}

/// Загрузить (или синтезировать на лету) аудио буфер выбранного трека.
pub fn load_or_generate_track_audio(
    entry: &super::manifest::CalibTrackEntry,
    style: PreambleStyle,
) -> anyhow::Result<Vec<f32>> {
    if let Some(wav) = &entry.wav_path {
        if wav.is_file() {
            return super::wav_io::load_audio_mono_48k(wav);
        }
    }
    match entry.manifest.track_id {
        TRACK_ID_SYNTH_QUICK => Ok(generate_quick_check(style).0),
        TRACK_ID_SYNTH_ETUDE => Ok(generate_stress_etude(style).0),
        _ => anyhow::bail!(
            "для трека '{}' не найден WAV-файл",
            entry.manifest.title
        ),
    }
}
