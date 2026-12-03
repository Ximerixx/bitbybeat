//! GUI на egui: тумблеры/крутилки всего тракта + метры/спектр (md_plans/10 R0/R5).

use crate::audio;
use crate::config::{OscTransport, Source};
use crate::diag::{self, format_time, LogLevel};
use crate::osc_map::OSC_CHANNEL_LIST;
use crate::preset::{autosave_path, list_preset_files, AudioInputKey, UndoStack};
use crate::probe::{self, ProbeHistory, ProbeId, ProbeUi};
use crate::shared::{Metrics, Shared};
use eframe::egui;
use egui_plot::{Line, Plot, PlotPoints};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

enum CloseDialog {
    Ask,
}

pub struct App {
    shared: Arc<Shared>,
    cfg_edit: crate::config::Config,
    /// Последний сохранённый на диск (или загруженный) пресет.
    saved_baseline: crate::config::Config,
    /// Последний конфиг, отправленный в `shared.config`.
    last_committed: crate::config::Config,
    audio_applied: AudioInputKey,
    undo: UndoStack,
    devices: Vec<audio::DeviceInfo>,
    pw_nodes: Vec<audio::PipeWireNode>,
    pulse_sources: Vec<audio::PulseSource>,
    preset_path: String,
    host_edit: String,
    status: String,
    sig_win: [bool; 2],
    show_console: bool,
    console_cache: Vec<diag::LogEntry>,
    console_cache_ver: Option<u64>,
    log_debug: bool,
    log_info: bool,
    log_warning: bool,
    log_error: bool,
    log_target_filter: String,
    osc_error_dialog: Option<String>,
    close_dialog: Option<CloseDialog>,
    /// Разрешить закрыть окно даже с несохранённым пресетом.
    allow_exit_dirty: bool,
    autosave_timer: Instant,
    display_metrics: Metrics,
    show_osc_channels: bool,
    show_poster: bool,
    calib_ui: crate::calib::ui::CalibUiState,
    live_tune_started: Option<Instant>,
    live_tune_worker: Option<std::sync::mpsc::Receiver<crate::live_tune::LiveTuneOutcome>>,
    live_tune_last_auto: Instant,
    live_tune_status: Option<String>,
    probe: Option<ProbeId>,
    probe_hist: ProbeHistory,
}

impl App {
    pub fn new(shared: Arc<Shared>) -> Self {
        let cfg_edit = shared.config.load().as_ref().clone();
        let saved_baseline = cfg_edit.clone();
        let last_committed = cfg_edit.clone();
        let host_edit = cfg_edit.osc.host.clone();
        let audio_applied = AudioInputKey::from(&cfg_edit.input);
        Self {
            shared,
            cfg_edit,
            saved_baseline,
            last_committed,
            audio_applied,
            undo: UndoStack::new(),
            devices: audio::list_input_devices(),
            pw_nodes: audio::list_pipewire_nodes(),
            pulse_sources: audio::list_pulse_sources(),
            preset_path: "preset.ron".into(),
            host_edit,
            status: String::new(),
            sig_win: [false; 2],
            show_console: false,
            console_cache: Vec::new(),
            console_cache_ver: None,
            log_debug: false,
            log_info: true,
            log_warning: true,
            log_error: true,
            log_target_filter: String::new(),
            osc_error_dialog: None,
            close_dialog: None,
            allow_exit_dirty: false,
            autosave_timer: Instant::now(),
            display_metrics: Metrics::default(),
            show_osc_channels: false,
            show_poster: false,
            calib_ui: crate::calib::ui::CalibUiState::default(),
            live_tune_started: None,
            live_tune_worker: None,
            live_tune_last_auto: Instant::now(),
            live_tune_status: None,
            probe: None,
            probe_hist: ProbeHistory::new(),
        }
    }

    fn preset_dirty(&self) -> bool {
        self.cfg_edit != self.saved_baseline
    }

    fn audio_pending(&self) -> bool {
        AudioInputKey::from(&self.cfg_edit.input) != self.audio_applied
    }

    fn sync_host_edit(&mut self) {
        self.host_edit.clone_from(&self.cfg_edit.osc.host);
    }

    fn start_live_tune(&mut self) {
        if self.live_tune_started.is_some()
            || self.live_tune_worker.is_some()
            || self.calib_ui.live.is_some()
        {
            return;
        }
        self.shared.calib_tap.start();
        self.live_tune_started = Some(Instant::now());
        self.live_tune_last_auto = Instant::now();
        self.live_tune_status = Some("сбор живого звука (10 с)...".into());
    }

    fn poll_live_tune(&mut self) {
        if self.calib_ui.live.is_some() && self.live_tune_started.is_some() {
            self.live_tune_started = None;
            self.shared.calib_tap.stop();
            self.live_tune_status = Some("отменено: запущена калибровка".into());
        }
        if let Some(rx) = &self.live_tune_worker {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.live_tune_worker = None;
                    self.live_tune_status = Some(outcome.summary.clone());
                    if let Some(updated) = outcome.updated {
                        let prev = self.cfg_edit.clone();
                        self.cfg_edit.input_gain.gain = updated.input_gain.gain;
                        self.cfg_edit.detection.silence_gate_enabled =
                            updated.detection.silence_gate_enabled;
                        self.cfg_edit.detection.silence_gate_db =
                            updated.detection.silence_gate_db;
                        self.cfg_edit.detection.kick_hi_hz = updated.detection.kick_hi_hz;
                        self.cfg_edit.detection.kick_alpha = updated.detection.kick_alpha;
                        self.cfg_edit.detection.kick_floor = updated.detection.kick_floor;
                        self.cfg_edit.detection.snare_alpha = updated.detection.snare_alpha;
                        self.cfg_edit.detection.snare_floor = updated.detection.snare_floor;
                        self.cfg_edit.detection.rythm_alpha = updated.detection.rythm_alpha;
                        self.cfg_edit.detection.rythm_floor = updated.detection.rythm_floor;
                        self.cfg_edit.detection.neural_thresh = updated.detection.neural_thresh;
                        if let (Some(dst), Some(src)) =
                            (self.cfg_edit.bands.get_mut(0), updated.bands.first())
                        {
                            dst.pregain = src.pregain;
                        }
                        if let (Some(dst), Some(src)) =
                            (self.cfg_edit.bands.get_mut(2), updated.bands.get(2))
                        {
                            dst.pregain = src.pregain;
                        }
                        self.undo.record_change(prev, &self.cfg_edit);
                        self.commit_config_only();
                        diag::info("live_tune", outcome.summary);
                    } else {
                        diag::info("live_tune", outcome.summary);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.live_tune_worker = None;
                    self.live_tune_status = Some("ошибка потока анализа".into());
                }
            }
        }

        if let Some(t0) = self.live_tune_started {
            if t0.elapsed().as_secs_f32() >= crate::live_tune::LIVE_TUNE_DURATION_S {
                self.live_tune_started = None;
                let (raw_mono, sr) = self.shared.calib_tap.stop_and_take();
                let cfg_snap = self.cfg_edit.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                self.live_tune_worker = Some(rx);
                self.live_tune_status = Some("анализ окна...".into());
                std::thread::spawn(move || {
                    let res = crate::live_tune::analyze_live_window(&raw_mono, sr, &cfg_snap);
                    let _ = tx.send(res);
                });
            }
        } else if self.cfg_edit.detection.live_tune_auto
            && self.live_tune_worker.is_none()
            && self.calib_ui.live.is_none()
        {
            let interval_s =
                self.cfg_edit.detection.live_tune_interval_min.clamp(1.0, 60.0) * 60.0;
            if self.live_tune_last_auto.elapsed().as_secs_f32() >= interval_s {
                self.live_tune_last_auto = Instant::now();
                if self.display_metrics.raw_input_rms > 0.0005 {
                    self.start_live_tune();
                } else {
                    self.live_tune_status = Some("авто-тюн: на входе тишина, пропуск".into());
                }
            }
        }
    }

    fn commit_config_only(&mut self) {
        self.shared.config.store(self.cfg_edit.clone());
        self.last_committed = self.cfg_edit.clone();
        let v = self.shared.config.version();
        diag::debug("app", format!("config committed v{v}"));
    }

    fn apply_audio_restart(&mut self) {
        self.audio_applied = AudioInputKey::from(&self.cfg_edit.input);
        self.commit_config_only();
        self.shared.restart_audio.store(true, Ordering::Release);
    }

    fn mark_saved_baseline(&mut self) {
        self.saved_baseline = self.cfg_edit.clone();
    }

    fn save_preset_file(&mut self) -> String {
        self.cfg_edit.osc.normalize_known(OSC_CHANNEL_LIST);
        self.commit_config_only();
        match self.cfg_edit.save_ron(&self.preset_path) {
            Ok(_) => {
                self.mark_saved_baseline();
                format!("сохранено -> {}", self.preset_path)
            }
            Err(e) => format!("ошибка записи: {e}"),
        }
    }

    fn try_autosave(&mut self) {
        if !self.preset_dirty() {
            return;
        }
        if self.autosave_timer.elapsed().as_secs_f32() < 45.0 {
            return;
        }
        let path = autosave_path(&self.preset_path);
        let mut snap = self.cfg_edit.clone();
        snap.osc.normalize_known(OSC_CHANNEL_LIST);
        if let Err(e) = snap.save_ron(path.to_string_lossy().as_ref()) {
            diag::warn("app", format!("autosave: {e}"));
        } else {
            diag::info("app", format!("autosave -> {}", path.display()));
        }
        self.autosave_timer = Instant::now();
    }

    fn handle_undo_input(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.pointer.any_pressed()) {
            self.undo.on_pointer_pressed(&self.cfg_edit);
        }
        if ctx.input(|i| i.pointer.any_released()) {
            self.undo.on_pointer_released(&self.cfg_edit);
        }
        if !ctx.wants_keyboard_input() {
            let redo_pressed = ctx.input(|i| {
                i.modifiers.command
                    && (i.key_pressed(egui::Key::Y)
                        || (i.modifiers.shift && i.key_pressed(egui::Key::Z)))
            });
            let undo_pressed = ctx.input(|i| {
                i.modifiers.command && !i.modifiers.shift && i.key_pressed(egui::Key::Z)
            });
            if undo_pressed {
                if let Some(prev) = self.undo.undo(&self.cfg_edit) {
                    self.cfg_edit = prev;
                    self.sync_host_edit();
                    self.commit_config_only();
                }
            }
            if redo_pressed {
                if let Some(next) = self.undo.redo(&self.cfg_edit) {
                    self.cfg_edit = next;
                    self.sync_host_edit();
                    self.commit_config_only();
                }
            }
        }
    }
}

/// Большая "лампа" - квадрат, светящийся по значению 0..1 (md_plans/10: индикаторы kick/snare/rythm).
fn lamp(ui: &mut egui::Ui, label: &str, on: f32, color: egui::Color32) {
    let size = egui::vec2(84.0, 84.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter();
    let k = on.clamp(0.0, 1.0);
    let bg = egui::Color32::from_rgb(
        (color.r() as f32 * (0.18 + 0.82 * k)) as u8,
        (color.g() as f32 * (0.18 + 0.82 * k)) as u8,
        (color.b() as f32 * (0.18 + 0.82 * k)) as u8,
    );
    painter.rect_filled(rect, 8.0, bg);
    painter.rect_stroke(rect, 8.0, egui::Stroke::new(2.0_f32, color));
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(16.0),
        egui::Color32::WHITE,
    );
}

fn meter(ui: &mut egui::Ui, label: &str, v: f32, max: f32) {
    ui.horizontal(|ui| {
        ui.label(format!("{label}: {v:6.3}"));
        let frac = (v / max).clamp(0.0, 1.0);
        ui.add(egui::ProgressBar::new(frac).desired_width(160.0));
    });
}

/// Значение на входе детектора + порог, с которым оно сравнивается.
fn meter_detect(ui: &mut egui::Ui, label: &str, v: f32, thr: f32, max: f32) {
    ui.horizontal(|ui| {
        let over = v > thr;
        ui.label(format!("{label}: {v:6.3}"));
        let frac = if max > 1e-9 { (v / max).clamp(0.0, 1.0) } else { 0.0 };
        ui.add(egui::ProgressBar::new(frac).desired_width(120.0));
        let col = if over {
            egui::Color32::from_rgb(120, 255, 120)
        } else {
            egui::Color32::GRAY
        };
        ui.colored_label(col, format!("порог {thr:.3}"));
    });
}

/// Gain полосы: при адаптиве показываем базу (серую) и живое значение.
fn band_gain_ui(ui: &mut egui::Ui, manual: &mut f32, live: f32, adaptive_on: bool) {
    ui.horizontal(|ui| {
        if adaptive_on {
            let base = *manual;
            ui.add_enabled(false, egui::Slider::new(manual, 0.0..=10.0).text(format!("база {base:.2}")))
                .on_hover_text("значение из пресета. Сейчас его подменяет адаптив");
            ui.label("->");
            ui.colored_label(egui::Color32::from_rgb(255, 210, 80), format!("{live:.2}"));
            let frac = (live / 10.0).clamp(0.0, 1.0);
            ui.add(
                egui::ProgressBar::new(frac)
                    .fill(egui::Color32::from_rgb(255, 180, 60))
                    .desired_width(72.0),
            );
        } else {
            ui.add(egui::Slider::new(manual, 0.0..=10.0).text("крутизна после порога"))
                .on_hover_text("множитель после вычитания порога: влияет только на уровень полосы в OSC и лампах (на детекторы не влияет)");
        }
    });
}

fn latency_budget_ui(
    ui: &mut egui::Ui,
    ring: f32,
    compute_ms: f32,
    osc_jitter_ms: f32,
    osc_send_latency_ms: f32,
) {
    ui.vertical(|ui| {
        ui.label(format!(
            "latency: ring {:.0}%  compute {:.1}ms  OSC jitter {:.1}ms  send lag {:.1}ms",
            ring * 100.0,
            compute_ms,
            osc_jitter_ms,
            osc_send_latency_ms,
        ));
        ui.horizontal(|ui| {
            let ring_c = if ring > 0.7 {
                egui::Color32::RED
            } else if ring > 0.4 {
                egui::Color32::YELLOW
            } else {
                egui::Color32::GREEN
            };
            ui.colored_label(ring_c, "* ring");
            let cmp_c = if compute_ms > 12.0 {
                egui::Color32::RED
            } else if compute_ms > 8.0 {
                egui::Color32::YELLOW
            } else {
                egui::Color32::GREEN
            };
            ui.colored_label(cmp_c, "* compute");
            let jit_c = if osc_jitter_ms > 3.0 {
                egui::Color32::RED
            } else if osc_jitter_ms > 1.0 {
                egui::Color32::YELLOW
            } else {
                egui::Color32::GREEN
            };
            ui.colored_label(jit_c, "* osc");
        });
    });
}

fn restart_button(ui: &mut egui::Ui, pending: bool) -> egui::Response {
    let t = ui.ctx().input(|i| i.time);
    let blink_on = pending && ((t * 4.0).sin() > 0.0);
    let mut btn = egui::Button::new("применить (restart)");
    if pending {
        btn = btn.fill(if blink_on {
            egui::Color32::from_rgb(255, 200, 50)
        } else {
            egui::Color32::from_rgb(220, 70, 50)
        });
    }
    ui.add(btn).on_hover_text(if pending {
        "источник изменён - нажми, чтобы переподключить аудио"
    } else {
        "переподключить аудио с текущими настройками"
    })
}

fn refresh_console_cache(app: &mut App, force: bool) {
    let ver = app.shared.logs.version();
    if force || app.console_cache_ver != Some(ver) {
        app.console_cache = app.shared.logs.snapshot();
        app.console_cache_ver = Some(ver);
    }
}

fn log_entry_matches(
    e: &diag::LogEntry,
    debug: bool,
    info: bool,
    warning: bool,
    error: bool,
    target_filter: &str,
) -> bool {
    let pass = match e.level {
        LogLevel::Debug => debug,
        LogLevel::Info => info,
        LogLevel::Warning => warning,
        LogLevel::Error => error,
    };
    if !pass {
        return false;
    }
    let q = target_filter.trim();
    if q.is_empty() {
        return true;
    }
    e.target.to_ascii_lowercase().contains(&q.to_ascii_lowercase())
}

fn format_filtered_logs(
    entries: &[diag::LogEntry],
    debug: bool,
    info: bool,
    warning: bool,
    error: bool,
    target_filter: &str,
) -> String {
    let mut out = String::new();
    for e in entries {
        if !log_entry_matches(e, debug, info, warning, error, target_filter) {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!(
            "{} {} [{}] {}",
            format_time(e.at),
            e.level.label(),
            e.target,
            e.message
        ));
    }
    out
}

fn console_window(app: &mut App, ctx: &egui::Context) {
    refresh_console_cache(app, false);
    let mut open = app.show_console;
    let mut do_clear = false;
    let mut do_copy = false;
    egui::Window::new("Консоль")
        .open(&mut open)
        .default_size([720.0, 400.0])
        .resizable(true)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("Фильтр:");
                ui.checkbox(&mut app.log_debug, "debug");
                ui.checkbox(&mut app.log_info, "info");
                ui.checkbox(&mut app.log_warning, "warning");
                ui.checkbox(&mut app.log_error, "error");
                ui.add(
                    egui::TextEdit::singleline(&mut app.log_target_filter)
                        .hint_text("target (osc/audio/...)")
                        .desired_width(130.0),
                );
                if ui.button("копировать").clicked() {
                    do_copy = true;
                }
                if ui.button("очистить").clicked() {
                    do_clear = true;
                }
            });
            ui.separator();
            egui::ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                for e in &app.console_cache {
                    if !log_entry_matches(
                        e,
                        app.log_debug,
                        app.log_info,
                        app.log_warning,
                        app.log_error,
                        &app.log_target_filter,
                    ) {
                        continue;
                    }
                    ui.horizontal(|ui| {
                        ui.monospace(format_time(e.at));
                        let (r, g, b) = e.level.color_rgb();
                        ui.colored_label(egui::Color32::from_rgb(r, g, b), e.level.label());
                        ui.label(format!("[{}]", e.target));
                        ui.label(&e.message);
                    });
                }
            });
        });
    app.show_console = open;
    if do_copy {
        let text = format_filtered_logs(
            &app.console_cache,
            app.log_debug,
            app.log_info,
            app.log_warning,
            app.log_error,
            &app.log_target_filter,
        );
        ctx.copy_text(text);
    }
    if do_clear {
        app.shared.logs.clear();
        diag::info("app", "консоль очищена");
        refresh_console_cache(app, true);
    }
}

fn osc_channels_window(app: &mut App, ctx: &egui::Context) {
    let mut open = app.show_osc_channels;
    let mut do_save = false;
    let enabled_n = OSC_CHANNEL_LIST
        .iter()
        .filter(|(addr, _)| app.cfg_edit.osc.sends(addr))
        .count();
    egui::Window::new("OSC-каналы")
        .open(&mut open)
        .default_size([420.0, 560.0])
        .resizable(true)
        .show(ctx, |ui| {
            ui.label(format!(
                "Включено {enabled_n} из {}. Выкл - адрес не уходит в QLC.",
                OSC_CHANNEL_LIST.len()
            ));
            ui.weak(format!(
                "В файл попадает по кнопке сохранить пресет -> {}. Автосейв ({}) при старте не читается.",
                app.preset_path,
                autosave_path(&app.preset_path).display()
            ));
            ui.horizontal(|ui| {
                if ui.button("все вкл").clicked() {
                    for (addr, _) in OSC_CHANNEL_LIST {
                        app.cfg_edit.osc.set_sends(addr, true);
                    }
                }
                if ui.button("все выкл").clicked() {
                    for (addr, _) in OSC_CHANNEL_LIST {
                        app.cfg_edit.osc.set_sends(addr, false);
                    }
                }
                if ui.button("сохранить пресет").clicked() {
                    do_save = true;
                }
            });
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (addr, hint) in OSC_CHANNEL_LIST {
                    let mut on = app.cfg_edit.osc.sends(addr);
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut on, format!("/{addr}")).changed() {
                            app.cfg_edit.osc.set_sends(addr, on);
                        }
                        ui.weak(*hint);
                    });
                }
            });
        });
    app.show_osc_channels = open;
    if do_save {
        app.status = app.save_preset_file();
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if ctx.input(|i| i.viewport().close_requested())
            && self.preset_dirty()
            && !self.allow_exit_dirty
        {
            self.close_dialog = Some(CloseDialog::Ask);
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }

        // Перерисовка привязана к темпу данных, а не к частоте монитора: на 144-герцовом
        // экране лишние кадры рисуют те же значения. В фоне окно не читают — там хватает
        // редкого обновления, чтобы приложение не занимало ядро впустую во время шоу.
        let (focused, minimized) = ctx.input(|i| {
            let vp = i.viewport();
            (vp.focused, vp.minimized)
        });
        let period = if self.live_tune_started.is_some() || self.live_tune_worker.is_some() {
            repaint_period_s(focused, minimized, self.cfg_edit.gui_rate_hz).min(0.1)
        } else {
            repaint_period_s(focused, minimized, self.cfg_edit.gui_rate_hz)
        };
        ctx.request_repaint_after(std::time::Duration::from_secs_f32(period));

        let shared = self.shared.clone();
        self.handle_undo_input(ctx);
        self.try_autosave();

        if let Some(msg) = shared.logs.take_osc_error_dialog() {
            self.osc_error_dialog = Some(msg);
        }

        if let Some(msg) = self.osc_error_dialog.clone() {
            let mut open = true;
            egui::Window::new("Ошибка OSC")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.colored_label(egui::Color32::RED, &msg);
                    ui.horizontal(|ui| {
                        if ui.button("OK").clicked() {
                            self.osc_error_dialog = None;
                        }
                        if ui.button("Консоль").clicked() {
                            self.show_console = true;
                            self.osc_error_dialog = None;
                        }
                    });
                });
            if !open {
                self.osc_error_dialog = None;
            }
        }

        if matches!(self.close_dialog, Some(CloseDialog::Ask)) {
            let mut open = true;
            egui::Window::new("Сохранить пресет?")
                .open(&mut open)
                .collapsible(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("Есть несохранённые изменения. Сохранить перед выходом?");
                    ui.horizontal(|ui| {
                        if ui.button("Сохранить").clicked() {
                            let msg = self.save_preset_file();
                            if msg.starts_with("сохранено") {
                                self.status = msg;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            } else {
                                self.status = msg;
                            }
                            self.close_dialog = None;
                        }
                        if ui.button("Выйти без сохранения").clicked() {
                            self.allow_exit_dirty = true;
                            self.close_dialog = None;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        if ui.button("Отмена").clicked() {
                            self.close_dialog = None;
                        }
                    });
                });
            if !open {
                self.close_dialog = None;
            }
        }

        shared.metrics.copy_latest(&mut self.display_metrics);
        self.poll_live_tune();
        let m = self.display_metrics.clone();
        self.probe_hist.push(&self.display_metrics);
        let mut probe_hit: Option<ProbeId> = None;
        let preset_dirty = self.preset_dirty();

        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            egui::ScrollArea::horizontal().show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("Консоль").clicked() {
                        self.show_console = true;
                        refresh_console_cache(self, true);
                    }
                    if ui.button("OSC каналы").clicked() {
                        self.show_osc_channels = true;
                    }
                    if ui.button("Схема").clicked() {
                        self.show_poster = true;
                    }
                    if ui.button("Калибровка").clicked() {
                        self.calib_ui.refresh_lists();
                        self.calib_ui.open = true;
                    }
                    ui.separator();
                    if ui.add_enabled(self.undo.can_undo(), egui::Button::new("undo")).clicked() {
                        if let Some(prev) = self.undo.undo(&self.cfg_edit) {
                            self.cfg_edit = prev;
                            self.sync_host_edit();
                            self.commit_config_only();
                        }
                    }
                    if ui.add_enabled(self.undo.can_redo(), egui::Button::new("redo")).clicked() {
                        if let Some(next) = self.undo.redo(&self.cfg_edit) {
                            self.cfg_edit = next;
                            self.sync_host_edit();
                            self.commit_config_only();
                        }
                    }
                    ui.separator();
                    if preset_dirty {
                        ui.colored_label(
                            egui::Color32::from_rgb(255, 200, 80),
                            "* пресет изменён (не сохранён)",
                        );
                    }
                    ui.separator();
                    latency_budget_ui(
                        ui,
                        m.ringbuf_fill,
                        m.compute_dt_ms,
                        m.osc_jitter_ms,
                        m.osc_send_latency_ms,
                    );
                    ui.separator();
                    ui.label(format!(
                        "frame {}  bundleSeq {}  phase {:.2}  OSC ok/err {}/{}",
                        m.compute_frame_id, m.osc_bundle_seq, m.beat_phase, m.osc_send_ok, m.osc_send_err
                    ));
                    if let Some(e) = &m.osc_last_error {
                        ui.colored_label(egui::Color32::RED, format!("OSC: {e}"));
                    }
                });
            });
        });

        if self.show_console {
            console_window(self, ctx);
        }
        if self.show_osc_channels {
            osc_channels_window(self, ctx);
        }
        match crate::calib::ui::calib_window(
            &mut self.calib_ui,
            ctx,
            &shared,
            &self.cfg_edit,
            &m.device_name,
        ) {
            crate::calib::ui::CalibUiAction::None => {}
            crate::calib::ui::CalibUiAction::ApplyConfig {
                config,
                restart_audio,
            } => {
                let prev = self.cfg_edit.clone();
                self.cfg_edit = config;
                self.undo.record_change(prev, &self.cfg_edit);
                self.sync_host_edit();
                if restart_audio {
                    self.apply_audio_restart();
                } else {
                    self.commit_config_only();
                }
                self.status = "применён откалиброванный пресет".into();
            }
            crate::calib::ui::CalibUiAction::ApplyAndSave {
                config,
                path,
                restart_audio,
            } => {
                let prev = self.cfg_edit.clone();
                self.cfg_edit = config;
                self.undo.record_change(prev, &self.cfg_edit);
                self.sync_host_edit();
                self.preset_path = path;
                if restart_audio {
                    self.apply_audio_restart();
                }
                self.status = self.save_preset_file();
            }
        }

        // ─── Левая панель: вход + пресеты ───
        egui::SidePanel::left("left").resizable(true).default_width(320.0).show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.heading("Вход / Источник");
                let mut do_restart = false;
                let mut open_osc_channels = false;
                let audio_pending = self.audio_pending();
                {
                let cfg = &mut self.cfg_edit;

                egui::ComboBox::from_label("источник")
                    .selected_text(match cfg.input.source {
                        Source::Device => "Устройство / Бэкенд",
                        Source::File => "Аудиофайл (WAV/MP3)",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut cfg.input.source, Source::Device, "Устройство / Бэкенд");
                        ui.selectable_value(&mut cfg.input.source, Source::File, "Аудиофайл (WAV/MP3)");
                    });

                if cfg.input.source == Source::File {
                    let mut fp = cfg.input.file_path.clone().unwrap_or_default();
                    ui.horizontal(|ui| {
                        ui.label("Файл:");
                        if ui.add(egui::TextEdit::singleline(&mut fp).desired_width(220.0)).changed() {
                            cfg.input.file_path = if fp.trim().is_empty() { None } else { Some(fp) };
                        }
                    });
                    ui.weak("WAV читается нативно, MP3/FLAC/OGG — через ffmpeg (крутится по кругу).");
                } else {
                    let pm = ui.checkbox(&mut cfg.input.prefer_monitor, "предпочитать системный звук")
                        .on_hover_text("при режиме «Авто» автоматически выбрать системный звук: monitor (Linux) или loopback вывода (Windows)");
                    if pm.changed() && cfg.input.prefer_monitor {
                        if let Some(mon) = self.pulse_sources.iter().find(|s| s.is_monitor) {
                            cfg.input.pulse_source = Some(mon.name.clone());
                            cfg.input.device = None;
                        } else if audio::loopback_supported() {
                            cfg.input.pulse_source = None;
                            cfg.input.device = Some(audio::LOOPBACK_PREFIX.to_string());
                        }
                    }

                    ui.label("Аудиовход (PipeWire / Pulse / JACK / CPAL):");
                    crate::audio_picker::main_input_picker_ui(
                        ui,
                        "main_audio_input_picker",
                        290.0,
                        &mut cfg.input,
                        &self.pw_nodes,
                        &self.pulse_sources,
                        &self.devices,
                    );

                    // Выбор каналов для многоканальных устройств (CPAL/JACK/ASIO и нативный PipeWire!).
                    if cfg.input.pulse_source.is_none() {
                        let pw_ch = cfg
                            .input
                            .device
                            .as_deref()
                            .filter(|d| audio::is_pipewire_name(d))
                            .and_then(|d| self.pw_nodes.iter().find(|n| n.config_key == d))
                            .map(|n| n.channels)
                            .unwrap_or(0);
                        let nch = if pw_ch > 0 {
                            pw_ch
                        } else {
                            device_channels_for_pick(
                                cfg.input.device.as_deref(),
                                &m.device_name,
                                &self.devices,
                            )
                        };
                        if nch > 1 {
                            ui.label(format!("каналы устройства: {nch} - выбери нужные (1-2)"));
                            egui::ScrollArea::horizontal().max_height(64.0).show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    for i in 0..nch as usize {
                                        let mut on = cfg.input.channels_pick.contains(&i);
                                        if ui.toggle_value(&mut on, format!("{}", i + 1))
                                            .on_hover_text(format!("канал {} (индекс {i})", i + 1))
                                            .changed()
                                        {
                                            if on { cfg.input.channels_pick.push(i); }
                                            else { cfg.input.channels_pick.retain(|&x| x != i); }
                                            cfg.input.channels_pick.sort_unstable();
                                        }
                                    }
                                });
                            });
                            ui.weak("пусто = моно-даунмикс всех; выбранные усредняются в моно");
                        }
                    }
                }
                ui.horizontal(|ui| {
                    if ui.button("обновить списки").clicked() {
                        self.devices = audio::list_input_devices();
                        self.pw_nodes = audio::list_pipewire_nodes();
                        self.pulse_sources = audio::list_pulse_sources();
                        if cfg.input.source == crate::config::Source::Device
                            && cfg.input.prefer_monitor
                            && cfg.input.device.is_none()
                            && cfg.input.pulse_source.is_none()
                        {
                            if let Some(mon) = self.pulse_sources.iter().find(|s| s.is_monitor) {
                                cfg.input.pulse_source = Some(mon.name.clone());
                            }
                        }
                    }
                    if restart_button(ui, audio_pending).clicked() {
                        do_restart = true;
                    }
                });

                ui.separator();
                ui.heading("Пре-обработка");
                ui.weak("Цепочка: устройство -> моно -> (компрессор) -> входной гейн -> полосы / спектр / адаптив.");
                ui.checkbox(&mut cfg.compressor.enabled, "компрессор на входе")
                    .on_hover_text("сжимает громкость всего сигнала до фильтров полос; выкл - сырой звук в анализ");
                if cfg.compressor.enabled {
                    let c = &mut cfg.compressor.cfg;
                    ui.add(egui::Slider::new(&mut c.threshold_db, -60.0..=0.0).text("порог, дБ"))
                        .on_hover_text("тише порога не трогаем; громче - сжимаем");
                    ui.add(egui::Slider::new(&mut c.ratio, 0.05..=4.0).text("ratio"))
                        .on_hover_text(
                            "как в дампе audiodyna, не классический 4:1.\n\
                             1 = почти не трогает. Больше 1 - давит пики.\n\
                             Меньше 1 - пики раздувает (формула 1/ratio - 1).",
                        );
                    if c.ratio < 1.0 {
                        ui.colored_label(
                            egui::Color32::from_rgb(255, 160, 60),
                            format!("ratio {:.2} < 1: пики громче, не тише", c.ratio),
                        );
                    }
                    ui.add(egui::Slider::new(&mut c.makeup_db, -12.0..=24.0).text("компенсация, дБ"))
                        .on_hover_text("громкость после сжатия, чтобы уровень не просел");
                }
                let _ = probe::mapper_ui(
                    ui,
                    "Гейн входа (до DSP)",
                    "после компрессора, до полос/спектра/адаптива. Те же до + / x / после +. Дефолт x1, сигнал не трогает.",
                    &mut cfg.input_gain,
                    ProbeId::InputGain,
                    &mut probe_hit,
                );
                ui.checkbox(&mut cfg.dsp_rmspower, "считать /dsprms")
                    .on_hover_text("отдельный канал OSC: RMS всего кадра после компрессора и входного гейна. На полосы и детекторы не влияет");
                let _ = probe::mapper_ui(
                    ui,
                    "Громкость для /dsprms",
                    "вход: RMS всего кадра -> этот маппер -> OSC /dsprms. Полосы, kick/snare и адаптив сюда не смотрят.",
                    &mut cfg.dsp_gain,
                    ProbeId::DspRms,
                    &mut probe_hit,
                );

                ui.separator();
                let _ = probe::spectral_ui(ui, cfg, &m, &mut probe_hit);

                ui.separator();
                ui.heading("OSC");
                ui.checkbox(&mut cfg.osc.enabled, "включён");
                ui.horizontal(|ui| {
                    ui.label("транспорт");
                    if ui.selectable_label(cfg.osc.transport == OscTransport::Udp, "UDP").clicked() {
                        cfg.osc.transport = OscTransport::Udp;
                    }
                    if ui.selectable_label(cfg.osc.transport == OscTransport::Tcp, "TCP").clicked() {
                        cfg.osc.transport = OscTransport::Tcp;
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("host");
                    let r = ui.text_edit_singleline(&mut self.host_edit);
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if r.lost_focus() || enter {
                        let next = self.host_edit.trim();
                        if !next.is_empty() && next != cfg.osc.host {
                            cfg.osc.host = next.to_string();
                        }
                        self.host_edit.clone_from(&cfg.osc.host);
                    }
                });
                ui.add(egui::DragValue::new(&mut cfg.osc.port).range(1..=65535).prefix("port "));
                ui.checkbox(&mut cfg.osc.bundle, "bundle");
                ui.checkbox(&mut cfg.osc.bundle_meta, "meta: bundleSeq / bundleTime / bundleFrame")
                    .on_hover_text("счётчик и таймстамп в каждом bundle - приёмник выбирает новее по bundleSeq");
                ui.checkbox(&mut cfg.osc.clip_levels_at_zero, "low/mid/high >= 0 на OSC")
                    .on_hover_text("при отправке: отрицательные low/mid/high обрезаются до 0; внутри приложения значения без изменений");
                if ui.button("какие каналы слать...").clicked() {
                    open_osc_channels = true;
                }
                ui.collapsing("фаза / синхронизация", |ui| {
                    let p = &mut cfg.osc.phase;
                    ui.checkbox(&mut p.sync_timeline, "общая временная шкала (anti-drift)")
                        .on_hover_text("compute и OSC якорят sleep к одному origin");
                    ui.checkbox(&mut p.quantize_triggers, "квантовать триггеры к фазе")
                        .on_hover_text(
                            "Импульсы долей (trigger4k..16s) шлются на ближайшей отметке сетки фазы,\n\
                             а не в момент детекта (/kick, /snare, /rythm уходят сразу). Снижает разброс относительно такта,\n\
                             но добавляет задержку до 1 шага сетки. Выкл - минимальная задержка, больше джиттер.",
                        );
                    ui.add(egui::Slider::new(&mut p.phase_grid, 0.0625..=1.0).text("сетка фазы"));
                    ui.checkbox(&mut p.immediate_triggers, "немедленные импульсы (без очереди)");
                });

                }
                if open_osc_channels {
                    self.show_osc_channels = true;
                }
                if do_restart {
                    self.apply_audio_restart();
                }

                ui.separator();
                ui.heading("Пресеты");
                egui::ComboBox::from_label("файл")
                    .selected_text(self.preset_path.as_str())
                    .width(220.0)
                    .show_ui(ui, |ui| {
                        for p in list_preset_files() {
                            ui.selectable_value(&mut self.preset_path, p.clone(), p);
                        }
                    });
                ui.horizontal(|ui| {
                    ui.text_edit_singleline(&mut self.preset_path);
                });
                ui.horizontal_wrapped(|ui| {
                    if ui.button("сохранить пресет").clicked() {
                        self.status = self.save_preset_file();
                    }
                    if ui.button("загрузить").clicked() {
                        match crate::config::Config::load_ron(&self.preset_path) {
                            Ok(new) => {
                                self.cfg_edit = new;
                                self.mark_saved_baseline();
                                self.undo.clear();
                                self.sync_host_edit();
                                self.status = "загружено".into();
                                self.apply_audio_restart();
                            }
                            Err(e) => self.status = format!("ошибка: {e}"),
                        }
                    }
                    if ui.button("сброс (дефолт)").clicked() {
                        self.cfg_edit = crate::config::Config::default();
                        self.undo.clear();
                        self.sync_host_edit();
                        self.status = "сброшено к дефолту".into();
                        self.apply_audio_restart();
                    }
                    let auto_p = autosave_path(&self.preset_path);
                    if auto_p.is_file() && ui.button("восстановить autosave").clicked() {
                        match crate::config::Config::load_ron(auto_p.to_string_lossy().as_ref()) {
                            Ok(new) => {
                                self.cfg_edit = new;
                                self.undo.clear();
                                self.sync_host_edit();
                                self.status = format!("восстановлен {}", auto_p.display());
                                self.apply_audio_restart();
                            }
                            Err(e) => self.status = format!("ошибка autosave: {e}"),
                        }
                    }
                });
                if preset_dirty {
                    ui.colored_label(
                        egui::Color32::from_rgb(255, 200, 80),
                        "не сохранено в файл пресета (autosave - запасная копия, при старте не грузится)",
                    );
                    ui.weak(format!("копия: {}", autosave_path(&self.preset_path).display()));
                }
                ui.label(&self.status);
            });
        });

        // ─── Правая панель: метры/спектр ───
        egui::SidePanel::right("right").resizable(true).default_width(340.0).show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.heading("Метры");
                ui.label(format!("устройство: {}", m.device_name));
                ui.label(format!("sr: {:.0} Гц   OSC-каналов: {}", m.sample_rate, m.osc_channels));
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "BPM: {:.1} ({:.0}%)   phase: {:.2}",
                        m.bpm,
                        m.bpm_confidence * 100.0,
                        m.beat_phase
                    ));
                    if m.silenced {
                        ui.colored_label(egui::Color32::from_rgb(160, 160, 180), "[SILENCE]");
                    }
                });
                if m.kick_bar_pos > 0 || m.snare_bar_pos > 0 {
                    ui.label(format!(
                        "такт: kick {}/4  snare {}/4",
                        m.kick_bar_pos, m.snare_bar_pos
                    ));
                }
                if let Some(e) = &m.error { ui.colored_label(egui::Color32::RED, e); }
                if let Some(e) = &m.osc_last_error { ui.colored_label(egui::Color32::RED, format!("OSC: {e}")); }
                meter(ui, "input rms", m.input_rms, 1.0);
                ui.separator();
                meter(ui, "low",  m.band_levels[0], 2.0);
                meter(ui, "mid",  m.band_levels[1], 2.0);
                meter(ui, "high", m.band_levels[2], 2.0);
                ui.weak("OSC /low /mid /high (после gain, add, сглаживания)");
                ui.separator();
                let (det_hint, snare_scale) = match self.cfg_edit.detection.mode {
                    crate::config::DetectorMode::ClassicRms => (
                        "вход детекторов (Classic): kick=low*pregain, snare=high*pregain, rythm=flux 0..1",
                        2.0,
                    ),
                    crate::config::DetectorMode::TransientSuperFlux => (
                        "вход детекторов (SuperFlux): ODF vs адаптивный медианный порог",
                        1.0,
                    ),
                    crate::config::DetectorMode::NeuralTcn => (
                        "вход детекторов (Neural TCN): вероятность удара P (0..1) vs порог",
                        1.0,
                    ),
                };
                ui.weak(det_hint);
                meter_detect(ui, "kick in", m.detect[0], m.detect_thr[0], 1.0);
                meter_detect(ui, "snare in", m.detect[1], m.detect_thr[1], snare_scale);
                meter_detect(ui, "rythm in", m.detect[2], m.detect_thr[2], 1.0);
                ui.separator();
                ui.label(format!("kick  gate {:.0} trig {:.0}", m.kick.0, m.kick.1));
                ui.label(format!("snare gate {:.0} trig {:.0}", m.snare.0, m.snare.1));
                ui.label(format!("rythm trig {:.0}  flux {:.4}", m.rythm.1, m.flux));
                ui.separator();
                meter(ui, "centroid", m.centroid, 1.0);
                meter(ui, "fms", m.fms, 1.0);
                meter(ui, "sms", m.sms, 1.0);
                ui.separator();
                ui.label("спектр");
                if m.spectrum_len > 0 {
                    let bins = m.spectrum_len.min(crate::shared::SPECTRUM_DRAW_BINS);
                    let pts = PlotPoints::from_ys_f32(&m.spectrum[..bins]);
                    Plot::new("spec").height(120.0).show(ui, |p| p.line(Line::new(pts)));
                }
                ui.separator();
                ui.label(format!("control: L{:.2} M{:.2} H{:.2}", m.control.low_gain, m.control.mid_gain, m.control.high_gain));
                ui.label(format!("thr: kick {:.3} snare {:.3}", m.control.kick_thresh, m.control.snare_thresh));
                ui.label(format!("lag: {:.4}", m.control.lag_value));
            });
        });

        // ─── Верхняя панель: большие лампы сигналов ───
        egui::TopBottomPanel::top("lamps").show(ctx, |ui| {
            ui.horizontal(|ui| {
                lamp(ui, "KICK", m.kick_env, egui::Color32::from_rgb(255, 80, 60));
                lamp(ui, "SNARE", m.snare_env, egui::Color32::from_rgb(80, 160, 255));
                lamp(ui, "RYTHM", m.rythm_env, egui::Color32::from_rgb(120, 255, 120));
                ui.separator();
                lamp(ui, "LOW", (m.band_levels[0] / 1.5).clamp(0.0, 1.0), egui::Color32::from_rgb(255, 180, 60));
                lamp(ui, "MID", (m.band_levels[1] / 1.5).clamp(0.0, 1.0), egui::Color32::from_rgb(255, 230, 90));
                lamp(ui, "HIGH", (m.band_levels[2] / 1.5).clamp(0.0, 1.0), egui::Color32::from_rgb(200, 120, 255));
                ui.separator();
                ui.vertical(|ui| {
                    ui.add(egui::Slider::new(&mut self.cfg_edit.compute_rate_hz, 30.0..=480.0).text("анализ, Гц"))
                        .on_hover_text("как часто считаем полосы и детекторы. Выше - быстрее отклик ламп и hold");
                    ui.add(egui::Slider::new(&mut self.cfg_edit.osc_rate_hz, 1.0..=480.0).text("OSC, Гц"))
                        .on_hover_text("как часто шлём последний снимок в QLC. Не обязана совпадать с анализом");
                    ui.add(egui::Slider::new(&mut self.cfg_edit.gui_rate_hz, 5.0..=120.0).text("окно, Гц"))
                        .on_hover_text("частота перерисовки окна. На анализ и OSC не влияет; 60 Гц стоит примерно впятеро больше CPU, чем 30");
                });
            });
        });

        // ─── Центр: полосы / детекторы / адаптив ───
        egui::CentralPanel::default().show(ctx, |ui| {
            let control_on = self.cfg_edit.control.enabled;
            egui::ScrollArea::vertical().show(ui, |ui| {
                // ── Полосы: side by side ──
                ui.heading("Полосы");
                ui.weak("После компрессора и входного гейна звук режется на 3 фильтра. Дальше: RMS -> pregain -> порог -> gain -> add -> сглаживание -> OSC /low /mid /high и детекторы.");
                if control_on {
                    ui.weak("Адаптив включён: gain полосы берётся из громкости зала, крутилка ниже только база в пресете.");
                }
                let bands = &mut self.cfg_edit.bands;
                let live_gains = [m.control.low_gain, m.control.mid_gain, m.control.high_gain];
                if let Some(ncols) = band_columns(bands.len()) {
                    ui.columns(ncols, |cols| {
                        for (i, b) in bands.iter_mut().enumerate() {
                            let ui = &mut cols[i];
                            let live_gain = band_live_gain(&live_gains, i);
                            let band_r = ui.group(|ui| {
                                ui.horizontal(|ui| {
                                    ui.checkbox(&mut b.active, "").on_hover_text("выкл - полоса даёт 0, детектор на ней молчит");
                                    ui.strong(&b.name);
                                    probe::lupa_button(ui, ProbeId::Band(i as u8), &mut probe_hit);
                                });
                                ui.add(egui::DragValue::new(&mut b.cutoff_hz).range(20.0..=20000.0).speed(1.0).suffix(" Hz"))
                                    .on_hover_text("частота среза фильтра этой полосы");
                                ui.add(egui::DragValue::new(&mut b.rolloff_db_oct).range(6.0..=48.0).speed(0.5).prefix("спад "))
                                    .on_hover_text("крутизна фильтра, дБ/октава: круче - меньше соседних частот");
                                ui.add(egui::DragValue::new(&mut b.resonance).range(0.1..=20.0).speed(0.01).prefix("Q "))
                                    .on_hover_text("горбик на частоте среза");
                                ui.add(egui::Slider::new(&mut b.pregain, 0.0..=16.0).text("до порога x"))
                                    .on_hover_text("умножает RMS полосы до вычитания порога. Mid/high обычно выше, чтобы слабый RMS дотягивал");
                                ui.add(egui::Slider::new(&mut b.threshold, 0.0..=1.0).text("порог тишины"))
                                    .on_hover_text("вычитается из RMS. Ниже порога уровень полосы = 0");
                                band_gain_ui(ui, &mut b.gain, live_gain, control_on);
                                ui.add(egui::Slider::new(&mut b.add, -1.0..=1.0).text("сдвиг после"))
                                    .on_hover_text("после clamp 0..100, до сглаживания. Отрицательный - /low /mid /high уходят ниже 0. Для QLC есть тумблер clip >= 0.");
                                if b.add < 0.0 {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(255, 160, 60),
                                        format!("add {:+.2}: полоса может быть < 0", b.add),
                                    );
                                }
                                ui.add(egui::Slider::new(&mut b.smooth_s, 0.0..=1.0).text("сглаживание, с"))
                                    .on_hover_text("инерция огибающей. Больше - лампы и OSC менее дёрганые, удар размазан");
                            })
                            .response;
                            probe::open_on_right_click(&band_r, ProbeId::Band(i as u8), &mut probe_hit);
                        }
                    });
                } else {
                    ui.weak("Полосы не настроены (список bands в пресете пуст).");
                }

                ui.separator();
                ui.heading("Детекторы");
                {
                    let det_cfg = &mut self.cfg_edit.detection;
                    ui.horizontal(|ui| {
                        ui.label("Режим:");
                        ui.selectable_value(
                            &mut det_cfg.mode,
                            crate::config::DetectorMode::ClassicRms,
                            "Classic (RMS)",
                        );
                        ui.selectable_value(
                            &mut det_cfg.mode,
                            crate::config::DetectorMode::TransientSuperFlux,
                            "Transient (SuperFlux)",
                        );
                        ui.selectable_value(
                            &mut det_cfg.mode,
                            crate::config::DetectorMode::NeuralTcn,
                            "Neural (TCN)",
                        );
                        ui.separator();
                        ui.checkbox(&mut det_cfg.pll_beat_phase, "PLL /beatPhase")
                            .on_hover_text("гладкая непрерывная фаза 0..1 от BPM/PLL трекера (не замирает в ямах)");
                    });
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut det_cfg.silence_gate_enabled, "Silence Gate")
                            .on_hover_text("подавлять триггеры и не ронять flux_peak ниже порога тишины");
                        ui.add_enabled(
                            det_cfg.silence_gate_enabled,
                            egui::DragValue::new(&mut det_cfg.silence_gate_db)
                                .range(-85.0..=-15.0)
                                .speed(0.5)
                                .suffix(" dB"),
                        );
                        if det_cfg.mode == crate::config::DetectorMode::TransientSuperFlux {
                            ui.separator();
                            ui.add(
                                egui::DragValue::new(&mut det_cfg.kick_hi_hz)
                                    .range(95.0..=300.0)
                                    .speed(2.0)
                                    .prefix("kick до ")
                                    .suffix(" Гц"),
                            );
                            ui.add(
                                egui::DragValue::new(&mut det_cfg.median_window_s)
                                    .range(0.2..=2.0)
                                    .speed(0.05)
                                    .prefix("окно ")
                                    .suffix(" с"),
                            );
                            ui.checkbox(&mut det_cfg.hpss_whitening, "HPSS+отбел.")
                                .on_hover_text("каузальное отделение ударных от тянущихся басов/синтов (HPSS) + спектральное отбеливание");
                        }
                    });
                    let mut trigger_live_tune = false;
                    ui.horizontal(|ui| {
                        let busy = self.live_tune_started.is_some()
                            || self.live_tune_worker.is_some()
                            || self.calib_ui.live.is_some();
                        let btn_text = if let Some(t0) = self.live_tune_started {
                            format!(
                                "⏳ Лайв-тюн {:.1}/{:.0}с",
                                t0.elapsed().as_secs_f32().min(crate::live_tune::LIVE_TUNE_DURATION_S),
                                crate::live_tune::LIVE_TUNE_DURATION_S
                            )
                        } else if self.live_tune_worker.is_some() {
                            "⚙ Анализ...".into()
                        } else {
                            "⚡ Лайв-тюн (10с)".into()
                        };
                        if ui
                            .add_enabled(!busy, egui::Button::new(btn_text))
                            .on_hover_text("подстроить гейн, Silence Gate и α/пол под текущий живой звук с пульта за 10 с без прерывания шоу")
                            .clicked()
                        {
                            trigger_live_tune = true;
                        }
                        ui.checkbox(&mut det_cfg.live_tune_auto, "авто каждые")
                            .on_hover_text("автоматически запускать 10-сек лайв-тюн с заданным интервалом");
                        ui.add_enabled(
                            det_cfg.live_tune_auto,
                            egui::DragValue::new(&mut det_cfg.live_tune_interval_min)
                                .range(1.0..=30.0)
                                .speed(0.5)
                                .suffix(" мин"),
                        );
                    });
                    if let Some(st) = &self.live_tune_status {
                        ui.weak(format!("  {st}"));
                    }
                    if trigger_live_tune {
                        self.start_live_tune();
                    }
                }
                let is_sf = self.cfg_edit.detection.mode == crate::config::DetectorMode::TransientSuperFlux;
                let is_nn = self.cfg_edit.detection.mode == crate::config::DetectorMode::NeuralTcn;
                if is_sf {
                    ui.weak("SuperFlux (FFT 2048): kick=НЧ-транзиент, snare=пружина×Flatness−хэты, rythm=36 лог-полос. Порог = α × медиана + пол.");
                } else if is_nn {
                    ui.weak("Neural TCN (~55 КБ, чистый Rust): каузальная 1D-TCN предсказывает вероятности ударов Kick / Snare / Rythm (0..1).");
                } else {
                    ui.weak("Classic: kick смотрит RMS low, snare - high, rythm - спектральный flux. Выход 0/1 идёт в OSC (/kick /snare /rythm) и в счётчики долей.");
                }
                for (idx, d) in self.cfg_edit.detectors.iter_mut().enumerate() {
                    let manual = !control_on || idx == 2;
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut d.active, "").on_hover_text("выкл - нет импульсов в OSC");
                        ui.strong(&d.name);
                        if is_sf {
                            let (alpha, floor) = match idx {
                                0 => (&mut self.cfg_edit.detection.kick_alpha, &mut self.cfg_edit.detection.kick_floor),
                                1 => (&mut self.cfg_edit.detection.snare_alpha, &mut self.cfg_edit.detection.snare_floor),
                                _ => (&mut self.cfg_edit.detection.rythm_alpha, &mut self.cfg_edit.detection.rythm_floor),
                            };
                            ui.add(egui::DragValue::new(alpha).range(1.0..=6.0).speed(0.05).prefix("α "))
                                .on_hover_text("множитель скользящей медианы ODF (выше — строже, меньше ложных)");
                            ui.add(egui::DragValue::new(floor).range(0.005..=1.5).speed(0.005).prefix("пол "))
                                .on_hover_text("минимальный порог ODF в тихих местах");
                        } else if is_nn {
                            let p_thr = &mut self.cfg_edit.detection.neural_thresh[idx.min(2)];
                            ui.add(egui::DragValue::new(p_thr).range(0.10..=0.95).speed(0.01).prefix("порог P "))
                                .on_hover_text("порог вероятности TCN (0.10..0.95)");
                        } else {
                            ui.add_enabled(manual, egui::DragValue::new(&mut d.threshold).range(0.0..=100.0).speed(0.01).prefix("порог "))
                                .on_hover_text(if idx == 2 {
                                    "порог по flux (0..1)"
                                } else {
                                    "когда RMS полосы выше - gate. При адаптиве крутилка серая, порог считает кривая"
                                });
                        }
                        ui.add(egui::DragValue::new(&mut d.retrigger_s).range(0.0..=5.0).speed(0.005).prefix("пауза "))
                            .on_hover_text("после импульса столько секунд новый удар игнорируется");
                    });
                    ui.horizontal(|ui| {
                        let hyst_applicable = !is_sf && !is_nn;
                        let hyst_tip = if is_sf {
                            "в режиме SuperFlux не используется (скользящая медиана сама подавляет дребезг)"
                        } else if is_nn {
                            "в режиме Neural TCN гистерезис рассчитывается автоматически (0.25·P)"
                        } else {
                            "gate гаснет не на том же пороге, а ниже на d - меньше дрожи на границе"
                        };
                        ui.add_enabled(
                            hyst_applicable,
                            egui::Checkbox::new(&mut d.hysteresis_enabled, "гистерезис"),
                        )
                        .on_hover_text(hyst_tip);
                        ui.add_enabled(
                            hyst_applicable && d.hysteresis_enabled,
                            egui::DragValue::new(&mut d.hysteresis).range(0.0..=1.0).speed(0.005).prefix("d "),
                        )
                        .on_hover_text("gate выключается при уровне < порог - d");
                        ui.checkbox(&mut d.trigger_hold_enabled, "удержать 1")
                            .on_hover_text("OSC-триггер остаётся 1 после удара, не один кадр");
                        ui.add_enabled(
                            d.trigger_hold_enabled,
                            egui::DragValue::new(&mut d.trigger_hold_s).range(0.0..=5.0).speed(0.005).prefix("сек "),
                        )
                        .on_hover_text("гасить в 0, если столько секунд не было нового удара");
                    });
                }

                ui.separator();
                ui.heading("Адаптив (подстройка под громкость)");
                ui.weak("Цепочка: RMS всего входа -> масштаб -> инерция -> отсюда гейны полос и пороги kick/snare.");
                let c = &mut self.cfg_edit.control;
                ui.checkbox(&mut c.enabled, "включён")
                    .on_hover_text("подменяет gain полос и пороги kick/snare. Выкл - всё с крутилок полос/детекторов");
                let _ = probe::mapper_ui(
                    ui,
                    "Масштаб громкости зала",
                    "вход: RMS после компрессора -> этот маппер -> инерция. Отсюда живёт весь адаптив. На прямой OSC /dsprms не влияет.",
                    &mut c.corr_gain,
                    ProbeId::Corr,
                    &mut probe_hit,
                );
                ui.collapsing("инерция громкости", |ui| {
                    ui.weak("После масштаба, до гейнов полос и порогов. Помнит прошлое: зал не прыгает каждый кадр.");
                    let lag_r = ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.strong("инерция");
                            probe::lupa_button(ui, ProbeId::Lag, &mut probe_hit);
                        });
                        ui.add(egui::Slider::new(&mut c.lag.lag_up, 0.0..=10.0).text("вверх, медленнее"))
                            .on_hover_text("как быстро растём, когда стало громче");
                        ui.add(egui::Slider::new(&mut c.lag.lag_dn, 0.0..=10.0).text("вниз, медленнее"))
                            .on_hover_text("как быстро падаем, когда стало тише");
                        ui.add(egui::Slider::new(&mut c.lag.accel_up, 0.1..=10.0).text("ускорение вверх"))
                            .on_hover_text("предел рывка вверх");
                        ui.add(egui::Slider::new(&mut c.lag.accel_dn, 0.1..=10.0).text("ускорение вниз"))
                            .on_hover_text("предел рывка вниз");
                    })
                    .response;
                    probe::open_on_right_click(&lag_r, ProbeId::Lag, &mut probe_hit);
                });
                ui.collapsing("гейны полос от громкости", |ui| {
                    ui.weak("После инерции. Результат подставляется как gain low/mid/high вместо крутилки на полосе.");
                    let _ = probe::mapper_ui(ui, "-> gain low", "вход: инерция громкости -> gain полосы low", &mut c.low_gain, ProbeId::GainLow, &mut probe_hit);
                    let _ = probe::mapper_ui(ui, "-> gain mid", "вход: инерция громкости -> gain полосы mid", &mut c.mid_gain, ProbeId::GainMid, &mut probe_hit);
                    let _ = probe::mapper_ui(ui, "-> gain high", "вход: инерция громкости -> gain полосы high", &mut c.high_gain, ProbeId::GainHigh, &mut probe_hit);
                    ui.checkbox(&mut c.use_high_alt, "другой маппер для high")
                        .on_hover_text("вместо основного gain high взять запасной набор крутилок");
                    let _ = probe::mapper_ui(ui, "-> gain high (запасной)", "тот же вход (инерция), другой масштаб для high", &mut c.high_gain_alt, ProbeId::GainHigh, &mut probe_hit);
                });
                ui.collapsing("пороги kick / snare", |ui| {
                    ui.weak("После инерции: линейный маппер даёт x, кривая сжимает его в порог детектора. Голубая точка - x, жёлтая - порог. ПКМ - лупа по времени.");
                    let _ = probe::mapper_ui(ui, "к порогу kick", "вход: инерция -> x для кривой kick", &mut c.kick_map, ProbeId::KickMap, &mut probe_hit);
                    let _ = probe::sigmoid_ui(ui, "кривая порога kick", &mut c.kick_sigmoid, m.control.kick_x, ProbeId::KickSig, &mut probe_hit, &mut self.sig_win[0]);
                    let _ = probe::mapper_ui(ui, "к порогу snare", "вход: инерция -> x для кривой snare", &mut c.snare_map, ProbeId::SnareMap, &mut probe_hit);
                    let _ = probe::sigmoid_ui(ui, "кривая порога snare", &mut c.snare_sigmoid, m.control.snare_x, ProbeId::SnareSig, &mut probe_hit, &mut self.sig_win[1]);
                });
            });
        });

        {
            let ctrl = &mut self.cfg_edit.control;
            let _ = probe::sigmoid_window(ctx, "кривая порога kick", &mut self.sig_win[0], &mut ctrl.kick_sigmoid, m.control.kick_x);
        }
        {
            let ctrl = &mut self.cfg_edit.control;
            let _ = probe::sigmoid_window(ctx, "кривая порога snare", &mut self.sig_win[1], &mut ctrl.snare_sigmoid, m.control.snare_x);
        }

        if let Some(id) = probe_hit {
            self.probe = Some(id);
        }
        let _ = probe::poster(
            ctx,
            &mut self.show_poster,
            &mut self.cfg_edit,
            &m,
            &mut self.probe,
        );
        let _ = probe::popup(
            ctx,
            ProbeUi {
                slot: &mut self.probe,
                hist: &self.probe_hist,
                metrics: &m,
            },
            &mut self.cfg_edit,
        );

        // Короткий write-lock: коммитим конфиг сразу при любом изменении (drag и ввод с клавиатуры).
        let pointer_down = ctx.input(|i| i.pointer.any_down()) || ctx.dragged_id().is_some();
        if self.cfg_edit != self.last_committed {
            let prev = self.last_committed.clone();
            self.commit_config_only();
            if !pointer_down {
                self.undo.record_change(prev, &self.cfg_edit);
            }
        }
    }
}

fn repaint_period_s(focused: Option<bool>, minimized: Option<bool>, gui_rate_hz: f32) -> f32 {
    let active = focused.unwrap_or(true) && !minimized.unwrap_or(false);
    if active {
        let hz = if gui_rate_hz.is_finite() { gui_rate_hz } else { 30.0 };
        1.0 / hz.clamp(5.0, 240.0)
    } else {
        1.0 / 4.0
    }
}

fn band_columns(bands_len: usize) -> Option<usize> {
    (bands_len > 0).then_some(bands_len)
}

fn band_live_gain(live_gains: &[f32; 3], idx: usize) -> f32 {
    live_gains.get(idx).copied().unwrap_or(1.0)
}

fn device_channels_for_pick(
    device_cfg: Option<&str>,
    active_device_name: &str,
    devices: &[audio::DeviceInfo],
) -> u16 {
    let lookup = device_cfg.unwrap_or(active_device_name);
    if lookup.is_empty() || lookup == "-" {
        return 0;
    }
    devices
        .iter()
        .find(|d| d.name == lookup)
        .map(|d| d.channels)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn band_ui_helpers_handle_0_2_3_and_5_bands() {
        let live = [1.2, 2.3, 3.4];

        // 0 полос: ui.columns(0, ...) вызывать нельзя.
        assert_eq!(band_columns(0), None);

        // 2 полосы.
        assert_eq!(band_columns(2), Some(2));
        let g2: Vec<f32> = (0..2).map(|i| band_live_gain(&live, i)).collect();
        assert_eq!(g2, vec![1.2, 2.3]);

        // 3 полосы (штатный пресет).
        assert_eq!(band_columns(3), Some(3));
        let g3: Vec<f32> = (0..3).map(|i| band_live_gain(&live, i)).collect();
        assert_eq!(g3, vec![1.2, 2.3, 3.4]);

        // 5 полос: лишние полосы получают дефолтный живой гейн 1.0 без паники.
        assert_eq!(band_columns(5), Some(5));
        let g5: Vec<f32> = (0..5).map(|i| band_live_gain(&live, i)).collect();
        assert_eq!(g5, vec![1.2, 2.3, 3.4, 1.0, 1.0]);
    }

    #[test]
    fn repaint_period_throttles_background_and_minimized_windows() {
        // Активное не свёрнутое окно — работает на gui_rate_hz.
        assert!((repaint_period_s(Some(true), Some(false), 30.0) - 1.0 / 30.0).abs() < 1e-6);
        // Неизвестные флаги трактуются как активное окно.
        assert!((repaint_period_s(None, None, 60.0) - 1.0 / 60.0).abs() < 1e-6);

        // В фоне (перекрыто другим окном) — падает до 4 Гц.
        assert!((repaint_period_s(Some(false), Some(false), 60.0) - 0.25).abs() < 1e-6);
        // Wayland часто отдаёт minimized = None при потере фокуса — тоже должно троттлить до 4 Гц!
        assert!((repaint_period_s(Some(false), None, 60.0) - 0.25).abs() < 1e-6);
        // Свёрнутое окно — 4 Гц даже если focused = Some(true) или None.
        assert!((repaint_period_s(Some(true), Some(true), 60.0) - 0.25).abs() < 1e-6);
        assert!((repaint_period_s(None, Some(true), 60.0) - 0.25).abs() < 1e-6);

        // Зажим частоты в 5..=240 Гц.
        assert!((repaint_period_s(Some(true), Some(false), 1.0) - 1.0 / 5.0).abs() < 1e-6);
        assert!((repaint_period_s(Some(true), Some(false), 500.0) - 1.0 / 240.0).abs() < 1e-6);
    }

    #[test]
    fn device_channels_lookup_handles_explicit_and_default_devices() {
        let devs = vec![
            audio::DeviceInfo { name: "Mic".into(), channels: 2, is_loopback: false },
            audio::DeviceInfo { name: "Mixer 18ch".into(), channels: 18, is_loopback: false },
        ];
        // Явный выбор устройства.
        assert_eq!(device_channels_for_pick(Some("Mixer 18ch"), "Mic", &devs), 18);
        // device: None — смотрим по m.device_name.
        assert_eq!(device_channels_for_pick(None, "Mixer 18ch", &devs), 18);
        assert_eq!(device_channels_for_pick(None, "Mic", &devs), 2);
        // Неизвестное или пустое устройство.
        assert_eq!(device_channels_for_pick(None, "-", &devs), 0);
        assert_eq!(device_channels_for_pick(None, "", &devs), 0);
        assert_eq!(device_channels_for_pick(Some("Missing"), "Mic", &devs), 0);
    }

    #[test]
    fn console_filter_matches_levels_and_target_case_insensitively() {
        let e = diag::LogEntry {
            at: std::time::SystemTime::UNIX_EPOCH,
            level: LogLevel::Warning,
            target: "audio".into(),
            message: "xrun".into(),
        };
        assert!(log_entry_matches(&e, false, false, true, false, ""));
        assert!(log_entry_matches(&e, false, false, true, false, "AUD"));
        assert!(!log_entry_matches(&e, true, true, false, true, "audio"));
        assert!(!log_entry_matches(&e, false, false, true, false, "osc"));

        let text = format_filtered_logs(&[e], false, false, true, false, "aud");
        assert!(text.contains("WARN [audio] xrun"));
    }
}
