//! Пресеты: undo/redo, autosave, сравнение «сохранён / редактируется».

use crate::config::{Config, InputCfg, Source};
use std::path::{Path, PathBuf};

const UNDO_MAX: usize = 32;

/// Ключ аудиовхода — сравниваем только то, что влияет на restart.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AudioInputKey {
    pub source: Source,
    pub device: Option<String>,
    pub pulse_source: Option<String>,
    pub channels_pick: Vec<usize>,
    pub file_path: Option<String>,
}

impl From<&InputCfg> for AudioInputKey {
    fn from(i: &InputCfg) -> Self {
        Self {
            source: i.source,
            device: i.device.clone(),
            pulse_source: i.pulse_source.clone(),
            channels_pick: i.channels_pick.clone(),
            file_path: i.file_path.clone(),
        }
    }
}

pub struct UndoStack {
    past: Vec<Config>,
    future: Vec<Config>,
    /// Снимок на момент нажатия мыши (до drag).
    drag_anchor: Option<Config>,
}

impl UndoStack {
    pub fn new() -> Self {
        Self { past: Vec::new(), future: Vec::new(), drag_anchor: None }
    }

    /// Записать изменение напрямую (например, ввод с клавиатуры без drag).
    pub fn record_change(&mut self, before: Config, after: &Config) -> bool {
        if before == *after {
            return false;
        }
        if self.past.len() >= UNDO_MAX {
            self.past.remove(0);
        }
        self.past.push(before);
        self.future.clear();
        true
    }

    pub fn on_pointer_pressed(&mut self, cfg: &Config) {
        if self.drag_anchor.is_none() {
            self.drag_anchor = Some(cfg.clone());
        }
    }

    /// Вернуть true, если в стек попало новое состояние.
    pub fn on_pointer_released(&mut self, cfg: &Config) -> bool {
        let Some(before) = self.drag_anchor.take() else {
            return false;
        };
        self.record_change(before, cfg)
    }

    pub fn can_undo(&self) -> bool {
        !self.past.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.future.is_empty()
    }

    pub fn undo(&mut self, current: &Config) -> Option<Config> {
        let prev = self.past.pop()?;
        self.future.push(current.clone());
        Some(prev)
    }

    pub fn redo(&mut self, current: &Config) -> Option<Config> {
        let next = self.future.pop()?;
        self.past.push(current.clone());
        Some(next)
    }

    pub fn clear(&mut self) {
        self.past.clear();
        self.future.clear();
        self.drag_anchor = None;
    }
}

impl Default for UndoStack {
    fn default() -> Self {
        Self::new()
    }
}

pub fn autosave_path(preset_path: &str) -> PathBuf {
    let p = Path::new(preset_path);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("preset");
    let parent = p.parent().unwrap_or(Path::new("."));
    parent.join(format!("{stem}_autosave.ron"))
}

/// Список доступных файлов пресетов: `preset.ron` в текущем каталоге и `presets/*.ron` (отсортировано).
pub fn list_preset_files() -> Vec<String> {
    list_preset_files_in(Path::new("."))
}

pub(crate) fn list_preset_files_in(base: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if base.join("preset.ron").is_file() {
        out.push("preset.ron".to_string());
    }
    let presets_dir = base.join("presets");
    if let Ok(entries) = std::fs::read_dir(presets_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("ron") {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.ends_with("_autosave.ron") {
                    continue;
                }
                out.push(format!("presets/{name}"));
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with_rate(hz: f32) -> Config {
        Config { osc_rate_hz: hz, ..Default::default() }
    }

    #[test]
    fn release_without_press_records_nothing() {
        let mut s = UndoStack::new();
        assert!(!s.on_pointer_released(&cfg_with_rate(60.0)));
        assert!(!s.can_undo());
    }

    #[test]
    fn drag_without_change_records_nothing() {
        let mut s = UndoStack::new();
        let cfg = cfg_with_rate(60.0);
        s.on_pointer_pressed(&cfg);
        assert!(!s.on_pointer_released(&cfg));
        assert!(!s.can_undo());
    }

    #[test]
    fn undo_returns_state_from_before_the_drag() {
        let mut s = UndoStack::new();
        let before = cfg_with_rate(60.0);
        let after = cfg_with_rate(90.0);
        s.on_pointer_pressed(&before);
        assert!(s.on_pointer_released(&after));

        let undone = s.undo(&after).expect("undo available");
        assert_eq!(undone.osc_rate_hz, 60.0);
        assert!(!s.can_undo());
        assert!(s.can_redo());

        let redone = s.redo(&undone).expect("redo available");
        assert_eq!(redone.osc_rate_hz, 90.0);
    }

    #[test]
    fn nested_press_keeps_the_first_anchor() {
        // Второй pressed без released не должен затирать точку отсчёта drag.
        let mut s = UndoStack::new();
        s.on_pointer_pressed(&cfg_with_rate(60.0));
        s.on_pointer_pressed(&cfg_with_rate(75.0));
        assert!(s.on_pointer_released(&cfg_with_rate(90.0)));
        assert_eq!(s.undo(&cfg_with_rate(90.0)).unwrap().osc_rate_hz, 60.0);
    }

    #[test]
    fn new_edit_clears_the_redo_branch() {
        let mut s = UndoStack::new();
        s.on_pointer_pressed(&cfg_with_rate(60.0));
        s.on_pointer_released(&cfg_with_rate(90.0));
        s.undo(&cfg_with_rate(90.0));
        assert!(s.can_redo());

        s.on_pointer_pressed(&cfg_with_rate(60.0));
        s.on_pointer_released(&cfg_with_rate(120.0));
        assert!(!s.can_redo());
    }

    #[test]
    fn stack_is_bounded_and_drops_the_oldest_state() {
        let mut s = UndoStack::new();
        for i in 0..(UNDO_MAX + 5) {
            s.on_pointer_pressed(&cfg_with_rate(i as f32));
            s.on_pointer_released(&cfg_with_rate(i as f32 + 1000.0));
        }
        assert_eq!(s.past.len(), UNDO_MAX);
        // Самое старое состояние (0.0) вытеснено.
        assert!(s.past.iter().all(|c| c.osc_rate_hz >= 5.0));
    }

    #[test]
    fn clear_drops_history_and_pending_drag() {
        let mut s = UndoStack::new();
        s.on_pointer_pressed(&cfg_with_rate(60.0));
        s.on_pointer_released(&cfg_with_rate(90.0));
        s.on_pointer_pressed(&cfg_with_rate(90.0));
        s.clear();
        assert!(!s.can_undo());
        assert!(!s.can_redo());
        assert!(!s.on_pointer_released(&cfg_with_rate(120.0)));
    }

    #[test]
    fn undo_on_empty_stack_returns_none() {
        let mut s = UndoStack::new();
        assert!(s.undo(&cfg_with_rate(60.0)).is_none());
        assert!(s.redo(&cfg_with_rate(60.0)).is_none());
    }

    #[test]
    fn autosave_sits_next_to_the_preset() {
        assert_eq!(autosave_path("presets/hall.ron"), Path::new("presets/hall_autosave.ron"));
        assert_eq!(autosave_path("preset.ron"), Path::new("preset_autosave.ron"));
    }

    #[test]
    fn autosave_handles_paths_without_a_usable_stem() {
        // У пустого пути нет ни stem, ни родителя — падаем на «preset» в текущем каталоге.
        assert_eq!(autosave_path(""), Path::new(".").join("preset_autosave.ron"));
    }

    #[test]
    fn audio_key_ignores_fields_that_do_not_need_a_restart() {
        let mut a = InputCfg::default();
        let b = InputCfg { prefer_monitor: !a.prefer_monitor, ..Default::default() };
        assert_eq!(AudioInputKey::from(&a), AudioInputKey::from(&b));

        a.device = Some("hw:1".into());
        assert_ne!(AudioInputKey::from(&a), AudioInputKey::from(&b));
    }

    #[test]
    fn record_change_ignores_unchanged_clears_future_and_bounds() {
        let mut s = UndoStack::new();
        let c60 = cfg_with_rate(60.0);
        let c90 = cfg_with_rate(90.0);
        let c120 = cfg_with_rate(120.0);

        // Неизменный конфиг не пишется.
        assert!(!s.record_change(c60.clone(), &c60));
        assert!(!s.can_undo());

        // Запись изменения -> undo -> новое record_change чистит future.
        assert!(s.record_change(c60.clone(), &c90));
        assert!(s.can_undo());
        let undone = s.undo(&c90).unwrap();
        assert_eq!(undone.osc_rate_hz, 60.0);
        assert!(s.can_redo());

        assert!(s.record_change(c60, &c120));
        assert!(!s.can_redo());

        // Ограничение UNDO_MAX: самое старое вытесняется.
        s.clear();
        for i in 0..(UNDO_MAX + 4) {
            assert!(s.record_change(cfg_with_rate(i as f32), &cfg_with_rate(i as f32 + 1000.0)));
        }
        assert_eq!(s.past.len(), UNDO_MAX);
        assert!(s.past.iter().all(|c| c.osc_rate_hz >= 4.0));
    }

    #[test]
    fn list_preset_files_finds_and_sorts() {
        let dir = std::env::temp_dir().join(format!("bitbybeat_preset_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("presets")).unwrap();
        std::fs::write(dir.join("preset.ron"), "()").unwrap();
        std::fs::write(dir.join("presets/z_club.ron"), "()").unwrap();
        std::fs::write(dir.join("presets/a_hall.ron"), "()").unwrap();
        std::fs::write(dir.join("presets/a_hall_autosave.ron"), "()").unwrap();
        std::fs::write(dir.join("presets/readme.txt"), "hi").unwrap();

        let got = list_preset_files_in(&dir);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            got,
            vec![
                "preset.ron".to_string(),
                "presets/a_hall.ron".to_string(),
                "presets/z_club.ron".to_string(),
            ]
        );
    }
}
