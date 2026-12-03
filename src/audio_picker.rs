//! Единый группированный пикер аудиовходов и аудиовыходов для `egui`.
//!
//! Используется одновременно в главной левой панели (`gui.rs`) и в мастере калибровки (`calib/ui.rs`):
//! объединяет PulseAudio/PipeWire (физические микрофоны и `.monitor` отдельно),
//! Windows WASAPI loopback и железные CPAL-устройства (вкл. 18-канальный XR18) в один аккуратный список.

use crate::audio::{self, DeviceInfo, PipeWireNode, PulseSink, PulseSource, PwNodeKind};
use crate::calib::io_live::{CalibInputChoice, CalibOutputChoice, OutputDeviceInfo};
use crate::config::InputCfg;
use eframe::egui;

/// Унифицированный выбор аудиовхода для основного движка (`InputCfg`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MainInputChoice {
    /// Автоматический выбор (`device: None, pulse_source: None`, с учётом `prefer_monitor`).
    AutoDefault,
    /// Источник PulseAudio / PipeWire (`parec`).
    PulseSource(String),
    /// Устройство CPAL (железо ALSA/WASAPI, многоканальный XR18 или `loopback:...` на Windows).
    CpalDevice(String),
}

impl MainInputChoice {
    pub fn from_input_cfg(cfg: &InputCfg) -> Self {
        if let Some(p) = &cfg.pulse_source {
            Self::PulseSource(p.clone())
        } else if let Some(d) = &cfg.device {
            Self::CpalDevice(d.clone())
        } else {
            Self::AutoDefault
        }
    }

    pub fn apply_to_input_cfg(&self, cfg: &mut InputCfg) {
        let prev_device = cfg.device.clone();
        match self {
            Self::AutoDefault => {
                cfg.pulse_source = None;
                cfg.device = None;
            }
            Self::PulseSource(src) => {
                cfg.pulse_source = Some(src.clone());
                cfg.device = None;
                cfg.prefer_monitor = audio::is_monitor(src);
            }
            Self::CpalDevice(dev) => {
                cfg.pulse_source = None;
                cfg.device = Some(dev.clone());
                cfg.prefer_monitor = audio::is_loopback_name(dev) || audio::is_monitor(dev);
            }
        }
        if cfg.device != prev_device {
            cfg.channels_pick.clear();
        }
    }

    pub fn label(
        &self,
        pw_nodes: &[PipeWireNode],
        pulse_sources: &[PulseSource],
        devices: &[DeviceInfo],
    ) -> String {
        match self {
            Self::AutoDefault => "Авто (по умолчанию)".into(),
            Self::PulseSource(name) => format_pulse_source_label(name, pulse_sources),
            Self::CpalDevice(name) => format_device_label(name, pw_nodes, devices),
        }
    }
}

pub fn format_pulse_source_label(name: &str, pulse_sources: &[PulseSource]) -> String {
    if let Some(s) = pulse_sources.iter().find(|p| p.name == name) {
        let tag = if s.is_monitor { "monitor" } else { "микрофон" };
        format!("Pulse [{tag}]: {}", s.label())
    } else if audio::is_monitor(name) {
        format!("Pulse [monitor]: {name}")
    } else {
        format!("Pulse: {name}")
    }
}

pub fn format_device_label(
    name: &str,
    pw_nodes: &[PipeWireNode],
    devices: &[DeviceInfo],
) -> String {
    if audio::is_pipewire_name(name) {
        if let Some(n) = pw_nodes.iter().find(|n| n.config_key == name) {
            let tag = match n.kind {
                PwNodeKind::Source => "вход",
                PwNodeKind::Sink => "monitor",
                PwNodeKind::AppStream => "app",
            };
            return format!("PW [{tag}]: {} [{}ch]", n.label(), n.channels);
        }
        return format!("PW: {}", audio::display_device_name(name));
    }
    if audio::is_jack_name(name) {
        let base = audio::display_device_name(name);
        return format!("JACK: {base}");
    }
    if audio::is_asio_name(name) {
        let base = audio::display_device_name(name);
        return format!("ASIO: {base}");
    }
    if audio::is_loopback_name(name) {
        let base = audio::display_device_name(name);
        if base.is_empty() {
            "Loopback: системный вывод по умолчанию".into()
        } else {
            format!("Loopback: {base}")
        }
    } else if let Some(d) = devices.iter().find(|d| d.name == name) {
        format!("CPAL: {} [{}ch]", d.name, d.channels)
    } else {
        format!("CPAL: {name}")
    }
}

/// Единый группированный комбобокс выбора аудиовхода для главной левой панели
/// (PipeWire нативный + PulseAudio + JACK + ASIO + WASAPI Loopback + CPAL).
pub fn main_input_picker_ui(
    ui: &mut egui::Ui,
    id_salt: &str,
    width: f32,
    cfg: &mut InputCfg,
    pw_nodes: &[PipeWireNode],
    pulse_sources: &[PulseSource],
    devices: &[DeviceInfo],
) -> bool {
    let mut choice = MainInputChoice::from_input_cfg(cfg);
    let prev = choice.clone();
    let selected_text = choice.label(pw_nodes, pulse_sources, devices);

    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(selected_text)
        .width(width)
        .show_ui(ui, |ui| {
            ui.selectable_value(
                &mut choice,
                MainInputChoice::AutoDefault,
                "Авто (по умолчанию / системный звук)",
            );

            // 1. Нативный PipeWire (многоканальный XR18 без блокировки ALSA + захват приложений!)
            if !pw_nodes.is_empty() {
                ui.separator();
                ui.weak("— PipeWire (нативный, многоканальный и приложения) —");
                for n in pw_nodes {
                    let tag = match n.kind {
                        PwNodeKind::Source => "вход",
                        PwNodeKind::Sink => "monitor",
                        PwNodeKind::AppStream => "app",
                    };
                    ui.selectable_value(
                        &mut choice,
                        MainInputChoice::CpalDevice(n.config_key.clone()),
                        format!("PW [{tag}]: {} [{}ch]", n.label(), n.channels),
                    );
                }
            }

            // 2. PulseAudio (parec)
            if !pulse_sources.is_empty() {
                let mics: Vec<&PulseSource> = pulse_sources.iter().filter(|s| !s.is_monitor).collect();
                let mons: Vec<&PulseSource> = pulse_sources.iter().filter(|s| s.is_monitor).collect();
                if !mics.is_empty() {
                    ui.separator();
                    ui.weak("— PulseAudio (физические входы) —");
                    for s in mics {
                        ui.selectable_value(
                            &mut choice,
                            MainInputChoice::PulseSource(s.name.clone()),
                            format!("Pulse [микрофон]: {}", s.label()),
                        );
                    }
                }
                if !mons.is_empty() {
                    ui.separator();
                    ui.weak("— PulseAudio (мониторы / loopback) —");
                    for s in mons {
                        ui.selectable_value(
                            &mut choice,
                            MainInputChoice::PulseSource(s.name.clone()),
                            format!("Pulse [monitor]: {}", s.label()),
                        );
                    }
                }
            }

            // 3. Windows WASAPI Loopback
            if audio::loopback_supported() {
                ui.separator();
                ui.weak("— Системный вывод (WASAPI loopback) —");
                ui.selectable_value(
                    &mut choice,
                    MainInputChoice::CpalDevice(audio::LOOPBACK_PREFIX.to_string()),
                    "Loopback: вывод по умолчанию",
                );
                for d in devices.iter().filter(|d| d.is_loopback) {
                    ui.selectable_value(
                        &mut choice,
                        MainInputChoice::CpalDevice(d.name.clone()),
                        format!(
                            "Loopback: {} [{}ch]",
                            audio::display_device_name(&d.name),
                            d.channels
                        ),
                    );
                }
            }

            // 4. JACK / PipeWire-JACK
            let jack_devs: Vec<&DeviceInfo> = devices
                .iter()
                .filter(|d| !d.is_loopback && audio::is_jack_name(&d.name))
                .collect();
            if !jack_devs.is_empty() {
                ui.separator();
                ui.weak("— JACK / PipeWire-JACK (Patchbay) —");
                for d in jack_devs {
                    ui.selectable_value(
                        &mut choice,
                        MainInputChoice::CpalDevice(d.name.clone()),
                        format!("JACK: {} [{}ch]", audio::display_device_name(&d.name), d.channels),
                    );
                }
            }

            // 5. ASIO (Windows Pro Audio)
            let asio_devs: Vec<&DeviceInfo> = devices
                .iter()
                .filter(|d| !d.is_loopback && audio::is_asio_name(&d.name))
                .collect();
            if !asio_devs.is_empty() {
                ui.separator();
                ui.weak("— ASIO (Windows Pro Audio) —");
                for d in asio_devs {
                    ui.selectable_value(
                        &mut choice,
                        MainInputChoice::CpalDevice(d.name.clone()),
                        format!("ASIO: {} [{}ch]", audio::display_device_name(&d.name), d.channels),
                    );
                }
            }

            // 6. Базовый CPAL (ALSA / WASAPI / CoreAudio)
            let hw_devs: Vec<&DeviceInfo> = devices
                .iter()
                .filter(|d| {
                    !d.is_loopback && !audio::is_jack_name(&d.name) && !audio::is_asio_name(&d.name)
                })
                .collect();
            if !hw_devs.is_empty() {
                ui.separator();
                ui.weak("— CPAL (ALSA / WASAPI — железо и XR18) —");
                for d in hw_devs {
                    let tag = if audio::is_monitor(&d.name) {
                        format!("CPAL [mon]: {} [{}ch]", d.name, d.channels)
                    } else {
                        format!("CPAL: {} [{}ch]", d.name, d.channels)
                    };
                    ui.selectable_value(
                        &mut choice,
                        MainInputChoice::CpalDevice(d.name.clone()),
                        tag,
                    );
                }
            }
        });

    if choice != prev {
        choice.apply_to_input_cfg(cfg);
        true
    } else {
        false
    }
}

/// Текст выбранного входа для окна калибровки.
pub fn calib_input_label(
    choice: &CalibInputChoice,
    pulse_sources: &[PulseSource],
    devices: &[DeviceInfo],
    current_engine_dev: &str,
) -> String {
    match choice {
        CalibInputChoice::CurrentEngine => {
            if current_engine_dev.is_empty() || current_engine_dev == "-" {
                "Как в основной программе (текущий вход)".into()
            } else {
                format!("Текущий вход движка ({current_engine_dev})")
            }
        }
        CalibInputChoice::PulseSource(name) => format_pulse_source_label(name, pulse_sources),
        CalibInputChoice::CpalDevice(name) => format_device_label(name, &[], devices),
    }
}

/// Группированный пикер входа для мастера калибровки.
pub fn calib_input_picker_ui(
    ui: &mut egui::Ui,
    id_salt: &str,
    width: f32,
    choice: &mut CalibInputChoice,
    pulse_sources: &[PulseSource],
    devices: &[DeviceInfo],
    current_engine_dev: &str,
) {
    let selected = calib_input_label(choice, pulse_sources, devices, current_engine_dev);
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(selected)
        .width(width)
        .show_ui(ui, |ui| {
            ui.selectable_value(
                choice,
                CalibInputChoice::CurrentEngine,
                calib_input_label(
                    &CalibInputChoice::CurrentEngine,
                    pulse_sources,
                    devices,
                    current_engine_dev,
                ),
            );
            if !pulse_sources.is_empty() {
                ui.separator();
                ui.weak("— PulseAudio / PipeWire (физические входы) —");
                for s in pulse_sources.iter().filter(|s| !s.is_monitor) {
                    ui.selectable_value(
                        choice,
                        CalibInputChoice::PulseSource(s.name.clone()),
                        format!("Pulse [микрофон]: {}", s.label()),
                    );
                }
                ui.weak("— PulseAudio / PipeWire (мониторы / loopback) —");
                for s in pulse_sources.iter().filter(|s| s.is_monitor) {
                    ui.selectable_value(
                        choice,
                        CalibInputChoice::PulseSource(s.name.clone()),
                        format!("Pulse [monitor]: {}", s.label()),
                    );
                }
            }
            let hw_devs: Vec<&DeviceInfo> = devices
                .iter()
                .filter(|d| !d.is_loopback && !audio::is_jack_name(&d.name) && !audio::is_asio_name(&d.name))
                .collect();
            if !hw_devs.is_empty() {
                ui.separator();
                ui.weak("— CPAL (ALSA / WASAPI — для XR18 18ch) —");
                for d in hw_devs {
                    ui.selectable_value(
                        choice,
                        CalibInputChoice::CpalDevice(d.name.clone()),
                        format!("CPAL: {} [{}ch]", d.name, d.channels),
                    );
                }
            }
        });
}

/// Текст выбранного выхода для окна калибровки.
pub fn calib_output_label(choice: &CalibOutputChoice, pulse_sinks: &[PulseSink]) -> String {
    match choice {
        CalibOutputChoice::CpalDefault => "CPAL: По умолчанию (default)".into(),
        CalibOutputChoice::PulseSink(name) => {
            if let Some(s) = pulse_sinks.iter().find(|p| &p.name == name) {
                format!("Pulse: {}", s.label())
            } else {
                format!("Pulse: {name}")
            }
        }
        CalibOutputChoice::CpalDevice(name) => format!("CPAL: {name}"),
    }
}

/// Группированный пикер аудиовыхода (PulseAudio sinks + CPAL outputs) для мастера калибровки.
pub fn calib_output_picker_ui(
    ui: &mut egui::Ui,
    id_salt: &str,
    width: f32,
    choice: &mut CalibOutputChoice,
    pulse_sinks: &[PulseSink],
    output_devices: &[OutputDeviceInfo],
) {
    let selected = calib_output_label(choice, pulse_sinks);
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(selected)
        .width(width)
        .show_ui(ui, |ui| {
            if !pulse_sinks.is_empty() {
                ui.weak("— PulseAudio / PipeWire (pacat) —");
                for s in pulse_sinks {
                    ui.selectable_value(
                        choice,
                        CalibOutputChoice::PulseSink(s.name.clone()),
                        format!("Pulse: {}", s.label()),
                    );
                }
                ui.separator();
            }
            ui.weak("— CPAL (ALSA / WASAPI — для XR18 18ch) —");
            ui.selectable_value(
                choice,
                CalibOutputChoice::CpalDefault,
                "CPAL: По умолчанию (default)",
            );
            for d in output_devices {
                ui.selectable_value(
                    choice,
                    CalibOutputChoice::CpalDevice(d.name.clone()),
                    format!("CPAL: {} [{}ch]", d.name, d.channels),
                );
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_input_choice_roundtrips_and_clears_stale_channels_pick() {
        let mut cfg = InputCfg {
            channels_pick: vec![16, 17],
            ..Default::default()
        };

        MainInputChoice::PulseSource("alsa_input.mic".into()).apply_to_input_cfg(&mut cfg);
        assert_eq!(cfg.pulse_source.as_deref(), Some("alsa_input.mic"));
        assert_eq!(cfg.device, None);
        assert!(!cfg.prefer_monitor);
        assert_eq!(
            MainInputChoice::from_input_cfg(&cfg),
            MainInputChoice::PulseSource("alsa_input.mic".into())
        );

        MainInputChoice::CpalDevice("XR18".into()).apply_to_input_cfg(&mut cfg);
        assert_eq!(cfg.pulse_source, None);
        assert_eq!(cfg.device.as_deref(), Some("XR18"));
        assert!(cfg.channels_pick.is_empty());

        MainInputChoice::PulseSource("alsa_output.stereo.monitor".into())
            .apply_to_input_cfg(&mut cfg);
        assert!(cfg.prefer_monitor);
    }
}
