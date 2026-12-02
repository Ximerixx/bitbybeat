//! Окно мастера «Калибровка площадки» в `egui`.

use super::bake::{bake_custom_track, BakeOptions};
use super::chirp::PreambleStyle;
use super::io_live::{
    list_output_devices, LiveCalibHandle, LiveCalibRequest, LiveCalibStatus, OutputDeviceInfo,
};
use super::manifest::{list_available_tracks, CalibTrackEntry};
use super::optimizer::{CalibMode, CalibResult};
use super::{export_builtin_tracks, DEFAULT_TRACKS_DIR};
use crate::config::Config;
use crate::shared::Shared;
use eframe::egui;
use egui_plot::{Line, Plot, PlotPoints};
use std::path::PathBuf;
use std::sync::Arc;

/// Состояние окна мастера калибровки (живёт внутри `gui::App`).
pub struct CalibUiState {
    pub open: bool,
    pub mode: CalibMode,
    pub play_internally: bool,
    pub auto_channel_scan: bool,
    pub preamble_style: PreambleStyle,
    pub output_devices: Vec<OutputDeviceInfo>,
    pub selected_out_dev: Option<String>,
    /// Выходная пара каналов (0-based): `[0, 1]` = 1–2, `[16, 17]` = 17–18 (XR18 Aux).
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
        let output_devices = list_output_devices();
        Self {
            open: false,
            mode: CalibMode::MixerLine,
            play_internally: true,
            auto_channel_scan: true,
            preamble_style: PreambleStyle::FullTech,
            output_devices,
            selected_out_dev: None,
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
        self.output_devices = list_output_devices();
        self.tracks = list_available_tracks(std::path::Path::new(&self.tracks_dir));
        if self.selected_track_idx >= self.tracks.len() {
            self.selected_track_idx = 0;
        }
    }
}

/// Действие, которое окно калибровки просит выполнить главное приложение `gui::App`.
pub enum CalibUiAction {
    None,
    /// Применить откалиброванный конфиг (с сохранением старого в UndoStack + рестартом аудио при смене каналов).
    ApplyConfig { config: Config, restart_audio: bool },
    /// Применить и сразу сохранить в указанный файл пресета.
    ApplyAndSave {
        config: Config,
        path: String,
        restart_audio: bool,
    },
}

/// Отрисовать окно мастера калибровки площадки.
pub fn calib_window(
    state: &mut CalibUiState,
    ctx: &egui::Context,
    shared: &Arc<Shared>,
    current_cfg: &Config,
) -> CalibUiAction {
    if !state.open {
        return CalibUiAction::None;
    }

    // Опрашиваем живую сессию (если запущена)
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
                // Во время активной записи просим частую перерисовку прогресса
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
        .default_size([720.0, 620.0])
        .show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                // ── Шаг 1: режим тракта и способ запуска ──
                ui.heading("1. Тракт и способ запуска");
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!is_busy, |ui| {
                        ui.selectable_value(
                            &mut state.mode,
                            CalibMode::MixerLine,
                            "Через пульт / линию (XR18)",
                        );
                        ui.selectable_value(
                            &mut state.mode,
                            CalibMode::AcousticMic,
                            "Без пульта — микрофоном ноутбука",
                        );
                    });
                });

                if state.mode == CalibMode::MixerLine {
                    ui.add_enabled(
                        !is_busy,
                        egui::Checkbox::new(
                            &mut state.auto_channel_scan,
                            "Auto-Channel Finder (сканировать все 18 каналов XR18 и проверить фазу L/R)",
                        ),
                    );
                    if current_cfg.input.pulse_source.is_some() {
                        ui.colored_label(
                            egui::Color32::from_rgb(255, 200, 90),
                            "Совет для XR18: сейчас выбран PulseAudio (моно). Для 18-канального автопоиска выбери cpal-устройство XR18 в левой панели.",
                        );
                    }
                } else {
                    ui.weak("Акустический режим: замеряет срез НЧ капсюля ноутбука, дистанцию до порталов, гул зала (RT20) и проверяет системный шумодав ОС.");
                }

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!is_busy, |ui| {
                        ui.radio_value(&mut state.play_internally, true, "Проиграть отсюда (cpal out)");
                        ui.radio_value(&mut state.play_internally, false, "Жду внешний плеер (флешка/DAW/телефон)");
                    });
                });

                if state.play_internally {
                    ui.add_enabled_ui(!is_busy, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Выход:");
                            let out_label = state
                                .selected_out_dev
                                .as_deref()
                                .unwrap_or("По умолчанию (default)");
                            egui::ComboBox::from_id_salt("calib_out_dev")
                                .selected_text(out_label)
                                .width(280.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut state.selected_out_dev,
                                        None,
                                        "По умолчанию (default)",
                                    );
                                    for d in &state.output_devices {
                                        ui.selectable_value(
                                            &mut state.selected_out_dev,
                                            Some(d.name.clone()),
                                            format!("{} [{}ch]", d.name, d.channels),
                                        );
                                    }
                                });
                            if ui.button("обновить").clicked() {
                                state.refresh_lists();
                            }
                        });

                        // Выбор выходной пары каналов (для XR18 USB Returns 17/18 или 1/2)
                        let out_ch = state
                            .selected_out_dev
                            .as_ref()
                            .and_then(|name| state.output_devices.iter().find(|d| &d.name == name))
                            .map(|d| d.channels as usize)
                            .unwrap_or(2);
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
                            .width(380.0)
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
                        if ui.button("Обновить список").clicked() {
                            state.refresh_lists();
                        }
                        if ui.button("Экспорт WAV").on_hover_text("Выгрузить встроенные синтетические WAV + .cal.ron в calib_tracks/ для внешнего плеера").clicked() {
                            match export_builtin_tracks(std::path::Path::new(&state.tracks_dir), state.preamble_style) {
                                Ok(v) => {
                                    state.bake_status = format!("Экспортировано {} WAV в {}/", v.len(), state.tracks_dir);
                                    state.refresh_lists();
                                }
                                Err(e) => state.bake_status = format!("Ошибка экспорта: {e}"),
                            }
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.label("Стиль преамбулы:");
                        ui.radio_value(&mut state.preamble_style, PreambleStyle::FullTech, "FullTech (саундчек)");
                        ui.radio_value(&mut state.preamble_style, PreambleStyle::StealthClub, "StealthClub (мягко при людях)");
                    });

                    ui.collapsing("Подготовить свой любимый трек (.mp3 / .wav / .flac)", |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Файл:");
                            ui.add(egui::TextEdit::singleline(&mut state.bake_input_path).desired_width(340.0));
                        });
                        ui.horizontal(|ui| {
                            ui.label("Длина фрагмента, с:");
                            ui.add(egui::DragValue::new(&mut state.bake_duration_s).range(12.0..=55.0).speed(1.0));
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
                                play_internally: state.play_internally,
                                output_device: state.selected_out_dev.clone(),
                                output_pair: state.output_pair,
                                preamble_style: state.preamble_style,
                                selected_track: state.tracks.get(state.selected_track_idx).cloned(),
                                auto_channel_scan: state.auto_channel_scan,
                                tracks_dir: PathBuf::from(&state.tracks_dir),
                                base_config: current_cfg.clone(),
                            };
                            state.last_error = None;
                            state.live = Some(LiveCalibHandle::start(Arc::clone(shared), req));
                        }
                    } else if ui
                        .button(egui::RichText::new("⏹ Отмена").color(egui::Color32::from_rgb(255, 110, 90)))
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
                            format!("Воспроизвожу преамбулу и ловлю стартовый чирп... ({elapsed_s:.1} с)")
                        } else {
                            format!("Жду стартовый чирп внешнего трека на входе... ({elapsed_s:.1} с)")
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
                                .text(format!("запись {:.0}% (пик {:.3})", progress * 100.0, input_peak)),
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
                    ui.colored_label(egui::Color32::from_rgb(255, 100, 90), format!("Ошибка: {err}"));
                }

                // ── Шаг 3: диагностика площадки и сравнение До -> После ──
                if let Some(res) = state.last_result.clone() {
                    ui.separator();
                    ui.heading(format!("3. Результат: {}", res.track_title));

                    // Карточка паспорта тракта
                    ui.group(|ui| {
                        let d = &res.diagnostics;
                        let mut info = format!(
                            "Пик: {:.1} dBFS  |  SNR: {:.1} дБ  |  Срез НЧ: {:.0} Гц  |  RT20 (L/H): {:.2}/{:.2} с  |  Drift: {:.4}",
                            d.peak_dbfs, d.snr_db, d.f_low_knee_hz, d.rt20_low_s, d.rt20_high_s, d.clock_stretch
                        );
                        if let Some(lat) = d.roundtrip_latency_ms {
                            info.push_str(&format!("  |  Задержка: ~{lat:.0} мс"));
                        }
                        if !d.detected_channels.is_empty() {
                            let chs: Vec<String> = d.detected_channels.iter().map(|c| (c + 1).to_string()).collect();
                            info.push_str(&format!("  |  Каналы: [{}]", chs.join(",")));
                        }
                        ui.label(info);

                        for w in &d.warnings {
                            ui.colored_label(egui::Color32::from_rgb(255, 180, 70), format!("⚠ {w}"));
                        }
                        for n in &res.summary_notes {
                            ui.weak(format!("• {n}"));
                        }
                    });

                    // График измеренной АЧХ H(f)
                    if !res.diagnostics.freq_response_db.is_empty() {
                        let pts: PlotPoints = res
                            .diagnostics
                            .freq_response_db
                            .iter()
                            .map(|&(hz, db)| [(hz.max(20.0)).log10() as f64, db as f64])
                            .collect();
                        ui.label("Измеренная АЧХ тракта (log10 Гц: 1.7=50Гц, 2.0=100Гц, 3.0=1кГц, 4.0=10кГц; отн. дБ):");
                        Plot::new("calib_fr_plot")
                            .height(120.0)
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

                    // Таблица точности ДО -> ПОСЛЕ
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
                    let need_restart = res.calibrated_config.input.channels_pick
                        != current_cfg.input.channels_pick;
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
