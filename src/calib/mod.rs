//! Подсистема автокалибровки тракта площадки (`docs/calib_refaq/`).
//!
//! Поддерживает:
//! - линейный/USB-возврат с микшеров (включая 18-канальный Behringer XR18 с автопоиском каналов),
//! - автономную калибровку по воздуху встроенным микрофоном ноутбука (компенсация НЧ и RT20 зала),
//! - универсальный запуск треков (встроенный `cpal`-плеер или внешний плеер по синхро-чирпу),
//! - 2 встроенных синтетических генератора + запекание любых пользовательских треков (`--bake-track`).

pub mod bake;
pub mod chirp;
pub mod io_live;
pub mod manifest;
pub mod optimizer;
pub mod sim;
pub mod sweep;
pub mod synth;
pub mod ui;
pub mod wav_io;

use crate::config::Config;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

pub const DEFAULT_TRACKS_DIR: &str = "calib_tracks";

/// Выгрузить оба встроенных синтетических трека (`.wav` + `.cal.ron` + `.labels.txt`) в папку `dir`.
pub fn export_builtin_tracks(dir: &Path, style: chirp::PreambleStyle) -> Result<Vec<PathBuf>> {
    std::fs::create_dir_all(dir)?;
    let mut created = Vec::new();

    for (slug, (audio, mf)) in [
        ("01_synth_quick_check", synth::generate_quick_check(style)),
        ("02_synth_stress_etude", synth::generate_stress_etude(style)),
    ] {
        let wav = dir.join(format!("{slug}.wav"));
        let ron = dir.join(format!("{slug}.cal.ron"));
        let lbl = dir.join(format!("{slug}.labels.txt"));
        wav_io::write_wav_16bit_stereo_from_mono(&wav, &audio, manifest::CALIB_SAMPLE_RATE)?;
        mf.save_ron(&ron)?;
        bake::export_audacity_labels(&lbl, &mf)?;
        created.push(wav);
    }
    Ok(created)
}

/// Обработать CLI-флаги калибровки (`--export-cal-tracks`, `--bake-track`, `--calibrate-wav`, `--list-cal-tracks`).
/// Возвращает `Ok(true)`, если CLI-команда была выполнена и GUI запускать не нужно.
pub fn try_handle_cli(args: &[String]) -> Result<bool> {
    if let Some(i) = args.iter().position(|a| a == "--export-cal-tracks") {
        let dir = args
            .get(i + 1)
            .filter(|s| !s.starts_with("--"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_TRACKS_DIR));
        let style = if args.iter().any(|a| a == "--stealth") {
            chirp::PreambleStyle::StealthClub
        } else {
            chirp::PreambleStyle::FullTech
        };
        let files = export_builtin_tracks(&dir, style)?;
        println!("Экспортированы встроенные калибровочные треки в {}:", dir.display());
        for f in files {
            println!("  {}", f.display());
        }
        return Ok(true);
    }

    if let Some(i) = args.iter().position(|a| a == "--list-cal-tracks") {
        let dir = args
            .get(i + 1)
            .filter(|s| !s.starts_with("--"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_TRACKS_DIR));
        let list = manifest::list_available_tracks(&dir);
        println!("Доступные калибровочные треки ({}):", list.len());
        for e in list {
            let src = e
                .wav_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<встроенный синтезатор>".into());
            println!(
                "  [{:#06x}] {} | {:.1}s | K={} S={} R={} traps={} | {}",
                e.manifest.track_id,
                e.manifest.title,
                e.manifest.total_duration_s(),
                e.manifest.kicks.len(),
                e.manifest.snares.len(),
                e.manifest.rythms.len(),
                e.manifest.traps.len(),
                src
            );
        }
        return Ok(true);
    }

    if let Some(i) = args.iter().position(|a| a == "--bake-track") {
        let Some(input) = args.get(i + 1) else {
            bail!("использование: --bake-track <file.mp3|wav> [--out-dir dir] [--start sec] [--duration sec] [--slug name] [--stealth] [--labels file]");
        };
        let get_opt = |flag: &str| -> Option<String> {
            args.iter()
                .position(|a| a == flag)
                .and_then(|k| args.get(k + 1).cloned())
        };
        let opts = bake::BakeOptions {
            input_path: PathBuf::from(input),
            output_dir: get_opt("--out-dir")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_TRACKS_DIR)),
            slug: get_opt("--slug"),
            start_s: get_opt("--start").and_then(|s| s.parse::<f32>().ok()),
            duration_s: get_opt("--duration")
                .and_then(|s| s.parse::<f32>().ok())
                .unwrap_or(32.0),
            preamble_style: if args.iter().any(|a| a == "--stealth") {
                chirp::PreambleStyle::StealthClub
            } else {
                chirp::PreambleStyle::FullTech
            },
            labels_path: get_opt("--labels").map(PathBuf::from),
        };
        let res = bake::bake_custom_track(&opts)?;
        println!("Запечён калибровочный трек [{:#06x}]: {}", res.manifest.track_id, res.manifest.title);
        println!("  фрагмент : старт {:.1}s, тело {:.1}s (всего {:.1}s)", res.chosen_start_s, res.manifest.body_duration_s, res.manifest.total_duration_s());
        println!("  разметка : kicks={}, snares={}, rythms={}, traps={}, sections={}",
            res.manifest.kicks.len(),
            res.manifest.snares.len(),
            res.manifest.rythms.len(),
            res.manifest.traps.len(),
            res.manifest.sections.len(),
        );
        println!("  WAV      : {}", res.wav_path.display());
        println!("  Manifest : {}", res.manifest_path.display());
        println!("  Labels   : {}", res.labels_path.display());
        return Ok(true);
    }

    if let Some(i) = args.iter().position(|a| a == "--calibrate-wav") {
        let Some(rec_path) = args.get(i + 1) else {
            bail!("использование: --calibrate-wav <recorded.wav> [--mode mixer|mic] [--base preset.ron] [--out presets/venue.ron] [--tracks-dir calib_tracks]");
        };
        let get_opt = |flag: &str| -> Option<String> {
            args.iter()
                .position(|a| a == flag)
                .and_then(|k| args.get(k + 1).cloned())
        };
        let mode = match get_opt("--mode").as_deref() {
            Some("mic") | Some("acoustic") => optimizer::CalibMode::AcousticMic,
            _ => optimizer::CalibMode::MixerLine,
        };
        let base_cfg = match get_opt("--base") {
            Some(p) => Config::load_ron(&p)?,
            None => Config::load_ron("preset.ron").unwrap_or_default(),
        };
        let tracks_dir = get_opt("--tracks-dir")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_TRACKS_DIR));

        let mono = wav_io::load_audio_mono_48k(Path::new(rec_path))?;
        let res = optimizer::calibrate_from_recording(
            &mono,
            manifest::CALIB_SAMPLE_RATE,
            &base_cfg,
            mode,
            None,
            &tracks_dir,
        )?;

        println!("=== Калибровка площадки завершена ===");
        println!(
            "Трек     : {} [{:#06x}] (режим {:?}, sync SNR={:.1}x)",
            res.track_title, res.track_id, res.mode, res.sync.peak_to_median
        );
        println!(
            "Тракт    : peak={:.1} dBFS | SNR={:.1} dB | f_low_knee={:.0} Hz | RT20(L/H)={:.2}/{:.2}s | drift={:.5}",
            res.diagnostics.peak_dbfs,
            res.diagnostics.snr_db,
            res.diagnostics.f_low_knee_hz,
            res.diagnostics.rt20_low_s,
            res.diagnostics.rt20_high_s,
            res.diagnostics.clock_stretch,
        );
        for w in &res.diagnostics.warnings {
            println!("  [!] {w}");
        }
        println!(
            "Kick     : ДО  {:>2}/{} (FP={:<2}, miss={:.0}, dbl={}, trap={}, F={:.2})  ->  ПОСЛЕ {:>2}/{} (FP={:<2}, miss={:.0}, dbl={}, trap={}, F={:.2})",
            res.before.kick.tp_count(),
            res.before.kick.expected_hits,
            res.before.kick.fp_count(),
            res.before.kick.fn_missed,
            res.before.kick.double_triggers,
            res.before.kick.trap_fp,
            res.before.kick.f_beta,
            res.after.kick.tp_count(),
            res.after.kick.expected_hits,
            res.after.kick.fp_count(),
            res.after.kick.fn_missed,
            res.after.kick.double_triggers,
            res.after.kick.trap_fp,
            res.after.kick.f_beta,
        );
        println!(
            "Snare    : ДО  {:>2}/{} (FP={:<2}, miss={:.0}, dbl={}, trap={}, F={:.2})  ->  ПОСЛЕ {:>2}/{} (FP={:<2}, miss={:.0}, dbl={}, trap={}, F={:.2})",
            res.before.snare.tp_count(),
            res.before.snare.expected_hits,
            res.before.snare.fp_count(),
            res.before.snare.fn_missed,
            res.before.snare.double_triggers,
            res.before.snare.trap_fp,
            res.before.snare.f_beta,
            res.after.snare.tp_count(),
            res.after.snare.expected_hits,
            res.after.snare.fp_count(),
            res.after.snare.fn_missed,
            res.after.snare.double_triggers,
            res.after.snare.trap_fp,
            res.after.snare.f_beta,
        );
        println!(
            "Rythm    : ДО  {:>2}/{} (FP={:<2}, F={:.2})  ->  ПОСЛЕ {:>2}/{} (FP={:<2}, F={:.2})",
            res.before.rythm.tp_count(),
            res.before.rythm.expected_hits,
            res.before.rythm.fp_count(),
            res.before.rythm.f_beta,
            res.after.rythm.tp_count(),
            res.after.rythm.expected_hits,
            res.after.rythm.fp_count(),
            res.after.rythm.f_beta,
        );
        for n in &res.summary_notes {
            println!("  * {n}");
        }
        if let Some(out_path) = get_opt("--out") {
            res.calibrated_config.save_ron(&out_path)?;
            println!("Пресет сохранён -> {out_path}");
        }
        return Ok(true);
    }

    Ok(false)
}
