//! Окно мастера «Калибровка площадки» в `egui`.

use super::bake::{bake_custom_track, BakeOptions};
use super::chirp::PreambleStyle;
use super::io_live::{
    list_output_devices, CalibInputChoice, CalibOutputChoice, LiveCalibHandle, LiveCalibRequest,
    LiveCalibStatus, OutputDeviceInfo,
};
use super::manifest::{list_available_tracks, CalibTrackEntry};
use super::optimizer::{CalibMode, CalibResult};
use super::{export_builtin_tracks, DEFAULT_TRACKS_DIR};
use crate::audio::{self, DeviceInfo, PulseSink, PulseSource};
use crate::config::Config;
use crate::preset::AudioInputKey;
use crate::shared::Shared;
use eframe::egui;
use egui_plot::{Line, Plot, PlotPoints};
use std::path::PathBuf;
use std::sync::Arc;

/// Состояние окна мастера калибровки (живёт внутри `gui::App`).
pub struct CalibUiState {
    pub open: bool,
    pub mode: CalibMode,
    pub input_choice: CalibInputChoice,
    pub apply_input_to_config: bool,
    pub play_internally: bool,
    pub auto_channel_scan: bool,
    pub preamble_style: PreambleStyle,
    pub input_devices: Vec<DeviceInfo>,
    pub pulse_sources: Vec<PulseSource>,
    pub pulse_sinks: Vec<PulseSink>,
    pub output_devices: Vec<OutputDeviceInfo>,
    pub output_choice: CalibOutputChoice,
    /// Выходная пара каналов для CPAL (0-based): `[0, 1]` = 1–2, `[16, 17]` = 17–18 (XR18 Aux).
    pub output_pair: [usize; 2],
    pub tracks: Vec<CalibTrackEntry>,
    pub selected_track_idx: usize,
    pub tracks_dir: String,
    pub save_preset_path: String,
    pub bake_input_path: String,
    pub bake_duration_s: f32,
    pub bake_status: String,
    pub live: Option<LiveCalibHandle>,
    pub last_result: Option<CalibResult>,
    pub last_error: Option<String>,
}

impl Default for CalibUiState {
    fn default() -> Self {
        let tracks_dir = DEFAULT_TRACKS_DIR.to_string();
        let tracks = list_available_tracks(std::path::Path::new(&tracks_dir));
        let input_devices = audio::list_input_devices();
        let pulse_sources = audio::list_pulse_sources();
        let pulse_sinks = audio::list_pulse_sinks();
        let output_devices = list_output_devices();
        // На Linux по умолчанию предлагаем первый PulseAudio sink (как и в основной программе),
        // иначе — CPAL default.
        let output_choice = pulse_sinks
            .first()
            .map(|s| CalibOutputChoice::PulseSink(s.name.clone()))
            .unwrap_or(CalibOutputChoice::CpalDefault);
        Self {
            open: false,
            mode: CalibMode::MixerLine,
            input_choice: CalibInputChoice::CurrentEngine,
            apply_input_to_config: true,
            play_internally: true,
            auto_channel_scan: true,
            preamble_style: PreambleStyle::FullTech,
            input_devices,
            pulse_sources,
            pulse_sinks,
            output_devices,
            output_choice,
            output_pair: [0, 1],
            tracks,
            selected_track_idx: 0,
            tracks_dir,
            save_preset_path: "presets/venue_calibrated.ron".into(),
            bake_input_path: String::new(),
            bake_duration_s: 32.0,
            bake_status: String::new(),
            live: None,
            last_result: None,
            last_error: None,
        }
    }
}

impl CalibUiState {
    pub fn refresh_lists(&mut self) {
        self.input_devices = audio::list_input_devices();
        self.pulse_sources = audio::list_pulse_sources();
        self.pulse_sinks = audio::list_pulse_sinks();
        self.output_devices = list_output_devices();
        self.tracks = list_available_tracks(std::path::Path::new(&self.tracks_dir));
        if self.selected_track_idx >= self.tracks.len() {
            self.selected_track_idx = 0;
        }
    }

    /// Автоматически подобрать физический микрофон при переходе в режим «Микрофон ноутбука»,
    /// чтобы пользователь случайно не откалибровал цифровой `.monitor` loopback.
    fn pick_physical_mic_if_monitor(&mut self, current_engine_dev: &str) {
        let is_currently_monitor = match &self.input_choice {
            CalibInputChoice::CurrentEngine => audio::is_monitor(current_engine_dev),
            CalibInputChoice::PulseSource(n) => self
                .pulse_sources
                .iter()
                .find(|s| &s.name == n)
                .map(|s| s.is_monitor)
                .unwrap_or_else(|| audio::is_monitor(n)),
            CalibInputChoice::CpalDevice(n) => audio::is_loopback_name(n) || audio::is_monitor(n),
        };
        if !is_currently_monitor {
            return;
        }
        if let Some(mic) = self.pulse_sources.iter().find(|s| !s.is_monitor) {
            self.input_choice = CalibInputChoice::PulseSource(mic.name.clone());
        } else if let Some(dev) = self
            .input_devices
            .iter()
            .find(|d| !d.is_loopback && !audio::is_monitor(&d.name))
        {
            self.input_choice = CalibInputChoice::CpalDevice(dev.name.clone());
        }
    }
}

/// Действие, которое окно калибровки просит выполнить главное приложение `gui::App`.
pub enum CalibUiAction {
    None,
    ApplyConfig { config: Config, restart_audio: bool },
    ApplyAndSave {
        config: Config,
        path: String,
        restart_audio: bool,
    },
}

fn input_choice_label(
    choice: &CalibInputChoice,
    pulse_sources: &[PulseSource],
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
        CalibInputChoice::PulseSource(name) => {
            if let Some(s) = pulse_sources.iter().find(|p| &p.name == name) {
                let tag = if s.is_monitor { "monitor" } else { "микрофон" };
                format!("Pulse [{tag}]: {}", s.label())
            } else {
                format!("Pulse: {name}")
            }
        }
        CalibInputChoice::CpalDevice(name) => format!("CPAL: {name}"),
    }
}

fn output_choice_label(choice: &CalibOutputChoice, pulse_sinks: &[PulseSink]) -> String {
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

/// Отрисовать окно мастера калибровки площадки.
pub fn calib_window(
    state: &mut CalibUiState,
    ctx: &egui::Context,
    shared: &Arc<Shared>,
    current_cfg: &Config,
    current_engine_dev: &str,
) -> CalibUiAction {
    if !state.open {
        return CalibUiAction::None;
    }

    let mut live_status = LiveCalibStatus::Idle;
    if let Some(ref handle) = state.live {
        live_status = handle.status();
        match &live_status {
            LiveCalibStatus::Done(res) => {
                state.last_result = Some((**res).clone());
                state.last_error = None;
                state.live = None;
            }
            LiveCalibStatus::Failed(err) => {
                state.last_error = Some(err.clone());
                state.live = None;
            }
            LiveCalibStatus::Idle => {
                state.live = None;
            }
            _ => {
                ctx.request_repaint_after(std::time::Duration::from_millis(80));
            }
        }
    }

    let is_busy = state.live.is_some();
    let mut open = state.open;
    let mut action = CalibUiAction::None;

    egui::Window::new("Калибровка площадки (XR18 / Микрофон)")
        .open(&mut open)
        .resizable(true)
        .default_size([760.0, 660.0])
        .show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                // ── Шаг 1: режим тракта, вход (чем слушать) и выход (куда играть) ──
                ui.heading("1. Тракт, вход и выход");
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!is_busy, |ui| {
                        ui.selectable_value(
                            &mut state.mode,
                            CalibMode::MixerLine,
                            "Через пульт / линию (XR18)",
                        );
                        if ui
                            .selectable_value(
                                &mut state.mode,
                                CalibMode::AcousticMic,
                                "Без пульта — микрофоном ноутбука",
                            )
                            .clicked()
                        {
                            state.pick_physical_mic_if_monitor(current_engine_dev);
                        }
                    });
                    if ui.add_enabled(!is_busy, egui::Button::new("обновить устройства")).clicked() {
                        state.refresh_lists();
                    }
                });

                ui.add_space(4.0);
                // ── Вход калибровки (чем слушать!) ──
                ui.add_enabled_ui(!is_busy, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Вход (чем слушать):");
                        let in_label = input_choice_label(
                            &state.input_choice,
                            &state.pulse_sources,
                            current_engine_dev,
                        );
                        egui::ComboBox::from_id_salt("calib_in_dev")
                            .selected_text(in_label)
                            .width(420.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut state.input_choice,
                                    CalibInputChoice::CurrentEngine,
                                    input_choice_label(
                                        &CalibInputChoice::CurrentEngine,
                                        &state.pulse_sources,
                                        current_engine_dev,
                                    ),
                                );
                                // Сначала физические микрофоны PulseAudio, потом .monitor
                                if !state.pulse_sources.is_empty() {
                                    ui.separator();
                                    ui.weak("— PulseAudio / PipeWire (физические входы) —");
                                    for s in state.pulse_sources.iter().filter(|s| !s.is_monitor) {
                                        ui.selectable_value(
                                            &mut state.input_choice,
                                            CalibInputChoice::PulseSource(s.name.clone()),
                                            format!("Pulse [микрофон]: {}", s.label()),
                                        );
                                    }
                                    ui.weak("— PulseAudio / PipeWire (мониторы / loopback) —");
                                    for s in state.pulse_sources.iter().filter(|s| s.is_monitor) {
                                        ui.selectable_value(
                                            &mut state.input_choice,
                                            CalibInputChoice::PulseSource(s.name.clone()),
                                            format!("Pulse [monitor]: {}", s.label()),
                                        );
                                    }
                                }
                                if !state.input_devices.is_empty() {
                                    ui.separator();
                                    ui.weak("— CPAL (ALSA / WASAPI — для XR18 18ch) —");
                                    for d in &state.input_devices {
                                        if d.is_loopback {
                                            continue;
                                        }
                                        ui.selectable_value(
                                            &mut state.input_choice,
                                            CalibInputChoice::CpalDevice(d.name.clone()),
                                            format!("CPAL: {} [{}ch]", d.name, d.channels),
                                        );
                                    }
                                }
                            });
                    });

                    // Подсветка, если в акустическом режиме выбран цифровой .monitor
                    let selected_is_monitor = match &state.input_choice {
                        CalibInputChoice::CurrentEngine => audio::is_monitor(current_engine_dev),
                        CalibInputChoice::PulseSource(n) => state
                            .pulse_sources
                            .iter()
                            .find(|s| &s.name == n)
                            .map(|s| s.is_monitor)
                            .unwrap_or_else(|| audio::is_monitor(n)),
                        CalibInputChoice::CpalDevice(n) => audio::is_monitor(n),
                    };
                    if state.mode == CalibMode::AcousticMic && selected_is_monitor {
                        ui.colored_label(
                            egui::Color32::from_rgb(255, 130, 80),
                            "⚠ Выбран программный .monitor (loopback)! Он снимет ровную цифровую АЧХ вместо микрофона — выбери [микрофон] выше.",
                        );
                    }

                    if !matches!(state.input_choice, CalibInputChoice::CurrentEngine) {
                        ui.checkbox(
                            &mut state.apply_input_to_config,
                            "При применении пресета также переключить основной вход программы на этот источник",
                        );
                    }
                });

                if state.mode == CalibMode::MixerLine {
                    ui.add_enabled(
                        !is_busy,
                        egui::Checkbox::new(
                            &mut state.auto_channel_scan,
                            "Auto-Channel Finder (сканировать все 18 каналов XR18 на CPAL и проверить фазу L/R)",
                        ),
                    );
                } else {
                    ui.weak("Акустический режим: замеряет срез НЧ капсюля ноутбука, дистанцию до порталов, гул зала (RT20) и проверяет системный шумодав ОС.");
                }

                ui.add_space(6.0);
                // ── Выход калибровки (куда играть!) ──
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!is_busy, |ui| {
                        ui.radio_value(&mut state.play_internally, true, "Проиграть отсюда");
                        ui.radio_value(
                            &mut state.play_internally,
                            false,
                            "Жду внешний плеер (флешка / DAW / телефон)",
                        );
                    });
                });

                if state.play_internally {
                    ui.add_enabled_ui(!is_busy, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Выход (куда играть):");
                            let out_label =
                                output_choice_label(&state.output_choice, &state.pulse_sinks);
                            egui::ComboBox::from_id_salt("calib_out_dev")
                                .selected_text(out_label)
                                .width(420.0)
                                .show_ui(ui, |ui| {
                                    if !state.pulse_sinks.is_empty() {
                                        ui.weak("— PulseAudio / PipeWire (pacat) —");
                                        for s in &state.pulse_sinks {
                                            ui.selectable_value(
                                                &mut state.output_choice,
                                                CalibOutputChoice::PulseSink(s.name.clone()),
                                                format!("Pulse: {}", s.label()),
                                            );
                                        }
                                        ui.separator();
                                    }
                                    ui.weak("— CPAL (ALSA / WASAPI — для XR18 18ch) —");
                                    ui.selectable_value(
                                        &mut state.output_choice,
                                        CalibOutputChoice::CpalDefault,
                                        "CPAL: По умолчанию (default)",
                                    );
                                    for d in &state.output_devices {
                                        ui.selectable_value(
                                            &mut state.output_choice,
                                            CalibOutputChoice::CpalDevice(d.name.clone()),
                                            format!("CPAL: {} [{}ch]", d.name, d.channels),
                                        );
                                    }
                                });
                        });

                        // Выбор выходной пары каналов (актуально для многоканальных CPAL-выходов, напр. XR18 17–18)
                        let out_ch = match &state.output_choice {
                            CalibOutputChoice::CpalDevice(name) => state
                                .output_devices
                                .iter()
                                .find(|d| &d.name == name)
                                .map(|d| d.channels as usize)
                                .unwrap_or(2),
                            _ => 2,
                        };
                        if out_ch > 2 {
                            ui.horizontal(|ui| {
                                ui.label("Пара каналов вывода:");
                                let pairs = out_ch / 2;
                                egui::ComboBox::from_id_salt("calib_out_pair")
                                    .selected_text(format!(
                                        "{}-{}",
                                        state.output_pair[0] + 1,
                                        state.output_pair[1] + 1
                                    ))
                                    .show_ui(ui, |ui| {
                                        for p in 0..pairs {
                                            let a = p * 2;
                                            let b = a + 1;
                                            let hint = if a == 16 && out_ch == 18 {
                                                " (XR18 Aux USB)"
                                            } else {
                                                ""
                                            };
                                            ui.selectable_value(
                                                &mut state.output_pair,
                                                [a, b],
                                                format!("{}-{}{hint}", a + 1, b + 1),
                                            );
                                        }
                                    });
                            });
                        } else {
                            state.output_pair = [0, 1];
                        }
                    });
                }

                ui.separator();

                // ── Шаг 2: выбор калибровочного трека + запекание своих треков ──
                ui.heading("2. Калибровочный трек");
                ui.add_enabled_ui(!is_busy, |ui| {
                    ui.horizontal(|ui| {
                        let cur_title = state
                            .tracks
                            .get(state.selected_track_idx)
                            .map(|t| t.manifest.title.as_str())
                            .unwrap_or("(нет треков)");
                        egui::ComboBox::from_id_salt("calib_track_select")
                            .selected_text(cur_title)
                            .width(400.0)
                            .show_ui(ui, |ui| {
                                for (idx, tr) in state.tracks.iter().enumerate() {
                                    ui.selectable_value(
                                        &mut state.selected_track_idx,
                                        idx,
                                        format!(
                                            "{} [K:{} S:{}]",
                                            tr.manifest.title,
                                            tr.manifest.kicks.len(),
                                            tr.manifest.snares.len()
                                        ),
                                    );
                                }
                            });
                        if ui.button("Обновить").clicked() {
                            state.refresh_lists();
                        }
                        if ui
                            .button("Экспорт WAV")
                            .on_hover_text("Выгрузить встроенные синтетические WAV + .cal.ron в calib_tracks/ для внешнего плеера")
                            .clicked()
                        {
                            match export_builtin_tracks(
                                std::path::Path::new(&state.tracks_dir),
                                state.preamble_style,
                            ) {
                                Ok(v) => {
                                    state.bake_status = format!(
                                        "Экспортировано {} WAV в {}/",
                                        v.len(),
                                        state.tracks_dir
                                    );
                                    state.refresh_lists();
                                }
                                Err(e) => state.bake_status = format!("Ошибка экспорта: {e}"),
                            }
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.label("Стиль преамбулы:");
                        ui.radio_value(
                            &mut state.preamble_style,
                            PreambleStyle::FullTech,
                            "FullTech (саундчек)",
                        );
                        ui.radio_value(
                            &mut state.preamble_style,
                            PreambleStyle::StealthClub,
                            "StealthClub (мягко при людях)",
                        );
                    });

                    ui.collapsing("Подготовить свой любимый трек (.mp3 / .wav / .flac)", |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Файл:");
                            ui.add(
                                egui::TextEdit::singleline(&mut state.bake_input_path)
                                    .desired_width(360.0),
                            );
                        });
                        ui.horizontal(|ui| {
                            ui.label("Длина фрагмента, с:");
                            ui.add(
                                egui::DragValue::new(&mut state.bake_duration_s)
                                    .range(12.0..=55.0)
                                    .speed(1.0),
                            );
                            if ui.button("Запечь в calib_tracks/").clicked() {
                                let opts = BakeOptions {
                                    input_path: PathBuf::from(state.bake_input_path.trim()),
                                    output_dir: PathBuf::from(&state.tracks_dir),
                                    slug: None,
                                    start_s: None,
                                    duration_s: state.bake_duration_s,
                                    preamble_style: state.preamble_style,
                                    labels_path: None,
                                };
                                match bake_custom_track(&opts) {
                                    Ok(r) => {
                                        state.bake_status = format!(
                                            "Готово: {} (K={} S={}, фрагмент с {:.0}с)",
                                            r.wav_path.display(),
                                            r.manifest.kicks.len(),
                                            r.manifest.snares.len(),
                                            r.chosen_start_s
                                        );
                                        state.refresh_lists();
                                    }
                                    Err(e) => state.bake_status = format!("Ошибка запекания: {e}"),
                                }
                            }
                        });
                        if !state.bake_status.is_empty() {
                            ui.weak(&state.bake_status);
                        }
                    });
                });

                ui.add_space(6.0);
                // ── Кнопка старт / стоп и прогресс ──
                ui.horizontal(|ui| {
                    if !is_busy {
                        let btn_text = if state.play_internally {
                            "▶ Запустить калибровку"
                        } else {
                            "📡 Слушать внешний трек"
                        };
                        if ui
                            .button(egui::RichText::new(btn_text).strong().size(15.0))
                            .clicked()
                        {
                            let req = LiveCalibRequest {
                                mode: state.mode,
                                input_choice: state.input_choice.clone(),
                                play_internally: state.play_internally,
                                output_choice: state.output_choice.clone(),
                                output_pair: state.output_pair,
                                preamble_style: state.preamble_style,
                                selected_track: state.tracks.get(state.selected_track_idx).cloned(),
                                auto_channel_scan: state.auto_channel_scan,
                                apply_input_to_config: state.apply_input_to_config,
                                tracks_dir: PathBuf::from(&state.tracks_dir),
                                base_config: current_cfg.clone(),
                            };
                            state.last_error = None;
                            state.live = Some(LiveCalibHandle::start(Arc::clone(shared), req));
                        }
                    } else if ui
                        .button(
                            egui::RichText::new("⏹ Отмена")
                                .color(egui::Color32::from_rgb(255, 110, 90)),
                        )
                        .clicked()
                    {
                        if let Some(ref h) = state.live {
                            h.cancel();
                        }
                        state.live = None;
                    }
                });

                match &live_status {
                    LiveCalibStatus::ListeningForChirp {
                        elapsed_s,
                        input_peak,
                        playing_internal,
                    } => {
                        let msg = if *playing_internal {
                            format!(
                                "Воспроизвожу преамбулу и ловлю стартовый чирп... ({elapsed_s:.1} с)"
                            )
                        } else {
                            format!(
                                "Жду стартовый чирп внешнего трека на входе... ({elapsed_s:.1} с)"
                            )
                        };
                        ui.colored_label(egui::Color32::from_rgb(120, 210, 255), msg);
                        ui.add(
                            egui::ProgressBar::new(input_peak.clamp(0.0, 1.0))
                                .text(format!("уровень входа: {:.3}", input_peak)),
                        );
                    }
                    LiveCalibStatus::Recording {
                        track_title,
                        progress,
                        input_peak,
                    } => {
                        ui.colored_label(
                            egui::Color32::from_rgb(130, 255, 140),
                            format!("Пойман трек «{track_title}» — идёт запись тракта..."),
                        );
                        ui.add(
                            egui::ProgressBar::new(*progress)
                                .show_percentage()
                                .text(format!(
                                    "запись {:.0}% (пик {:.3})",
                                    progress * 100.0,
                                    input_peak
                                )),
                        );
                    }
                    LiveCalibStatus::Optimizing { track_title } => {
                        ui.colored_label(
                            egui::Color32::YELLOW,
                            format!("Считаю оптимальный пресет по «{track_title}»..."),
                        );
                    }
                    _ => {}
                }

                if let Some(err) = &state.last_error {
                    ui.colored_label(
                        egui::Color32::from_rgb(255, 100, 90),
                        format!("Ошибка: {err}"),
                    );
                }

                // ── Шаг 3: диагностика площадки и сравнение До -> После ──
                if let Some(res) = state.last_result.clone() {
                    ui.separator();
                    ui.heading(format!("3. Результат: {}", res.track_title));

                    ui.group(|ui| {
                        let d = &res.diagnostics;
                        if !d.input_used.is_empty() {
                            ui.strong(format!("Записано с входа: {}", d.input_used));
                        }
                        let mut info = format!(
                            "Пик: {:.1} dBFS  |  SNR: {:.1} дБ  |  Срез НЧ: {:.0} Гц  |  RT20 (L/H): {:.2}/{:.2} с  |  Drift: {:.4}",
                            d.peak_dbfs,
                            d.snr_db,
                            d.f_low_knee_hz,
                            d.rt20_low_s,
                            d.rt20_high_s,
                            d.clock_stretch
                        );
                        if let Some(lat) = d.roundtrip_latency_ms {
                            info.push_str(&format!("  |  Задержка: ~{lat:.0} мс"));
                        }
                        if !d.detected_channels.is_empty() {
                            let chs: Vec<String> = d
                                .detected_channels
                                .iter()
                                .map(|c| (c + 1).to_string())
                                .collect();
                            info.push_str(&format!("  |  Каналы: [{}]", chs.join(",")));
                        }
                        ui.label(info);

                        for w in &d.warnings {
                            ui.colored_label(
                                egui::Color32::from_rgb(255, 180, 70),
                                format!("⚠ {w}"),
                            );
                        }
                        for n in &res.summary_notes {
                            ui.weak(format!("• {n}"));
                        }
                    });

                    if !res.diagnostics.freq_response_db.is_empty() {
                        let pts: PlotPoints = res
                            .diagnostics
                            .freq_response_db
                            .iter()
                            .map(|&(hz, db)| [(hz.max(20.0)).log10() as f64, db as f64])
                            .collect();
                        ui.label("Измеренная АЧХ тракта (log10 Гц: 1.7=50Гц, 2.0=100Гц, 3.0=1кГц, 4.0=10кГц; отн. дБ):");
                        Plot::new("calib_fr_plot")
                            .height(130.0)
                            .allow_drag(false)
                            .allow_zoom(false)
                            .show(ui, |plot_ui| {
                                plot_ui.line(
                                    Line::new(pts)
                                        .name("H(f) dB")
                                        .color(egui::Color32::from_rgb(100, 210, 255)),
                                );
                            });
                    }

                    egui::Grid::new("calib_score_grid")
                        .striped(true)
                        .min_col_width(110.0)
                        .show(ui, |ui| {
                            ui.strong("Канал");
                            ui.strong("До калибровки");
                            ui.strong("После калибровки");
                            ui.end_row();

                            let row = |ui: &mut egui::Ui,
                                       name: &str,
                                       b: &super::optimizer::ChannelScore,
                                       a: &super::optimizer::ChannelScore| {
                                ui.label(name);
                                ui.label(format!(
                                    "{}/{} (FP={}, F={:.2})",
                                    b.tp_count(),
                                    b.expected_hits,
                                    b.fp_count(),
                                    b.f_beta
                                ));
                                let col = if a.f_beta >= b.f_beta {
                                    egui::Color32::from_rgb(120, 255, 130)
                                } else {
                                    egui::Color32::YELLOW
                                };
                                ui.colored_label(
                                    col,
                                    format!(
                                        "{}/{} (FP={}, F={:.2})",
                                        a.tp_count(),
                                        a.expected_hits,
                                        a.fp_count(),
                                        a.f_beta
                                    ),
                                );
                                ui.end_row();
                            };
                            row(ui, "Kick", &res.before.kick, &res.after.kick);
                            row(ui, "Snare", &res.before.snare, &res.after.snare);
                            row(ui, "Rythm", &res.before.rythm, &res.after.rythm);
                        });

                    ui.add_space(6.0);
                    let need_restart = AudioInputKey::from(&res.calibrated_config.input)
                        != AudioInputKey::from(&current_cfg.input);
                    ui.horizontal(|ui| {
                        if ui
                            .button(egui::RichText::new("✓ Применить пресет").strong())
                            .on_hover_text("Применить настройки в движок (старые сохранятся в Undo — можно откатить Ctrl+Z)")
                            .clicked()
                        {
                            action = CalibUiAction::ApplyConfig {
                                config: res.calibrated_config.clone(),
                                restart_audio: need_restart,
                            };
                        }
                        ui.add(
                            egui::TextEdit::singleline(&mut state.save_preset_path)
                                .desired_width(220.0),
                        );
                        if ui.button("Применить и сохранить").clicked() {
                            action = CalibUiAction::ApplyAndSave {
                                config: res.calibrated_config.clone(),
                                path: state.save_preset_path.clone(),
                                restart_audio: need_restart,
                            };
                        }
                    });
                }
            });
        });

    state.open = open;
    action
}
