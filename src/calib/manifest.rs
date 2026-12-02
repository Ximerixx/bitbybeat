//! Формат манифеста калибровочного трека (`.cal.ron`) и реестр треков.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const CALIB_SCHEMA_VERSION: u32 = 1;
pub const CALIB_SAMPLE_RATE: u32 = 48_000;
pub const PREAMBLE_DURATION_S: f32 = 4.0;
pub const TAIL_DURATION_S: f32 = 0.5;
pub const TAIL_CHIRP_OFFSET_FROM_BODY_END_S: f32 = 0.15;

pub const TRACK_ID_SYNTH_QUICK: u16 = 0x0001;
pub const TRACK_ID_SYNTH_ETUDE: u16 = 0x0002;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrackKind {
    SynthQuick,
    SynthEtude,
    MusicBaked,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrackEvent {
    /// Время относительно начала музыкального тела (`Body`, т.е. после преамбулы).
    pub t: f32,
    /// Вес события (1.0 для основных ударов, 0.3..0.6 для ghost-нот / разгонов).
    pub weight: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrapKind {
    SustainedSubBass,
    HiHatRollNoSnare,
    LoudMelodicBreak,
    Silence,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrapZone {
    pub t0: f32,
    pub t1: f32,
    pub kind: TrapKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SectionRole {
    QuietBreak,
    LoudDrop,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrackSection {
    pub t0: f32,
    pub t1: f32,
    pub role: SectionRole,
    pub ref_rms: f32,
}

/// Эталонный профиль чистого цифрового тела трека (шаг ~50 мс) для сравнения с приходом.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReferenceProfile {
    pub step_s: f32,
    pub rms: Vec<f32>,
    pub low_rms: Vec<f32>,
    pub mid_rms: Vec<f32>,
    pub high_rms: Vec<f32>,
    pub centroid_p10_p90: (f32, f32),
    pub energy_p10_p90: (f32, f32),
    /// Эталонный пик-фактор тела (P95 / median RMS) — для детекции лимитера на пульте.
    pub crest_ratio: f32,
}

impl Default for ReferenceProfile {
    fn default() -> Self {
        Self {
            step_s: 0.05,
            rms: Vec::new(),
            low_rms: Vec::new(),
            mid_rms: Vec::new(),
            high_rms: Vec::new(),
            centroid_p10_p90: (10.0, 40.0),
            energy_p10_p90: (100.0, 2500.0),
            crest_ratio: 2.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CalibManifest {
    pub schema_version: u32,
    pub track_id: u16,
    pub title: String,
    pub kind: TrackKind,
    pub sample_rate: u32,
    pub preamble_body_offset_s: f32,
    pub body_duration_s: f32,
    /// Номинальное время начала хвостового чирпа относительно `t_start` (`0.0`).
    pub tail_chirp_offset_s: f32,
    pub kicks: Vec<TrackEvent>,
    pub snares: Vec<TrackEvent>,
    pub rythms: Vec<TrackEvent>,
    pub traps: Vec<TrapZone>,
    pub sections: Vec<TrackSection>,
    pub ref_profile: ReferenceProfile,
}

impl CalibManifest {
    pub fn total_duration_s(&self) -> f32 {
        self.preamble_body_offset_s + self.body_duration_s + TAIL_DURATION_S
    }

    pub fn save_ron(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let pretty = ron::ser::PrettyConfig::new()
            .depth_limit(4)
            .separate_tuple_members(false)
            .enumerate_arrays(false);
        let text = ron::ser::to_string_pretty(self, pretty)
            .context("сериализация манифеста .cal.ron")?;
        std::fs::write(path, text).with_context(|| format!("запись {}", path.display()))?;
        Ok(())
    }

    pub fn load_ron(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("чтение {}", path.display()))?;
        ron::from_str(&text).with_context(|| format!("разбор {}", path.display()))
    }
}

/// Элемент каталога доступных калибровочных треков (вшитые синтетические + запечённые в `calib_tracks/`).
#[derive(Clone, Debug)]
pub struct CalibTrackEntry {
    pub manifest: CalibManifest,
    /// Путь к `.wav` (None для вшитых синтетических, генерируемых на лету).
    pub wav_path: Option<PathBuf>,
    /// Путь к `.cal.ron` на диске (если загружен из папки).
    pub manifest_path: Option<PathBuf>,
}

/// Устойчивый 16-битный идентификатор трека из slug/имени (никогда не попадает в резерв `0x0000..=0x000F`).
pub fn track_id_from_slug(slug: &str) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in slug.as_bytes() {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    if crc <= 0x000F {
        crc | 0x0100
    } else {
        crc
    }
}

/// Собрать список всех доступных калибровочных треков: 2 вшитых синтетических + `dir/*.cal.ron`.
pub fn list_available_tracks(dir: &Path) -> Vec<CalibTrackEntry> {
    let mut out = vec![
        CalibTrackEntry {
            manifest: super::synth::quick_check_manifest(),
            wav_path: None,
            manifest_path: None,
        },
        CalibTrackEntry {
            manifest: super::synth::stress_etude_manifest(),
            wav_path: None,
            manifest_path: None,
        },
    ];

    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".cal.ron"))
        })
        .collect();
    paths.sort();

    for mp in paths {
        match CalibManifest::load_ron(&mp) {
            Ok(m) => {
                // Не дублировать встроенные synth_*, если они экспортированы в ту же папку:
                // просто подвязываем их wav_path, если он есть.
                let wav_candidate = mp.with_file_name(
                    mp.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .trim_end_matches(".cal.ron")
                        .to_string()
                        + ".wav",
                );
                let wav_path = if wav_candidate.is_file() {
                    Some(wav_candidate)
                } else {
                    None
                };
                if let Some(existing) = out.iter_mut().find(|e| e.manifest.track_id == m.track_id) {
                    if existing.wav_path.is_none() {
                        existing.wav_path = wav_path;
                        existing.manifest_path = Some(mp);
                    }
                } else {
                    out.push(CalibTrackEntry {
                        manifest: m,
                        wav_path,
                        manifest_path: Some(mp),
                    });
                }
            }
            Err(e) => {
                crate::diag::warn("calib", format!("пропущен манифест {}: {e}", mp.display()));
            }
        }
    }
    out
}

/// Найти трек по 16-битному ID (сначала среди вшитых, затем в `calib_tracks/`).
pub fn find_track_by_id(dir: &Path, track_id: u16) -> Option<CalibTrackEntry> {
    list_available_tracks(dir)
        .into_iter()
        .find(|e| e.manifest.track_id == track_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_id_never_collides_with_reserved_synth_range() {
        for s in ["", "a", "angel", "flashing_lights", "perturbator", "kidsgonemad"] {
            let id = track_id_from_slug(s);
            assert!(id > 0x000F, "slug '{s}' produced reserved id {id:#06x}");
        }
        assert_ne!(track_id_from_slug("angel"), track_id_from_slug("flashing_lights"));
    }
}
