# Архитектура, потоки и синхронизация

## Потоковая модель

В рантайме работают **4 потока** (плюс дочерний процесс `parec`, если выбран Pulse):

```
[Audio Producer]  ──lock-free SPSC ringbuf (96k f32 = 2s @ 48kHz)──▶  [Engine Thread]
  (cpal callback                                                        (compute_rate_hz,
   или reader parec)                                                     дефолт 120 Гц)
                                                                          │        │
                                                    OscDoubleBuffer       │        │ MetricsDoubleBuffer
                                                    + TriggerQueue        │        │
                                                                          ▼        ▼
                                                                    [OSC Thread]  [GUI Main Thread]
                                                                    (osc_rate_hz,  (eframe/egui,
                                                                     дефолт 60 Гц)  gui_rate_hz = 30 Гц,
                                                                          │         в фоне 4 Гц)
                                                                          │               │
                                                                          ▼               │ ConfigHandle
                                                                    UDP / TCP :7700       │ + restart_audio
                                                                                          ▼
                                                                                   (читают Engine + OSC)
```

Ключевая идея: **DSP не крутится в audio callback**. Audio-поток только даунмиксит кадры в моно `f32` и пушит в lock-free `ringbuf::HeapRb<f32>`. Вся математика идёт в `engine` на `compute_rate_hz` (30..480 Гц), отправка сети — в `osc` на `osc_rate_hz` (1..480 Гц), отрисовка — в главном потоке на `gui_rate_hz` (5..120 Гц, в свёрнутом/неактивном окне — 4 Гц).

## `Shared` (`src/shared.rs`)

Общая структура в `Arc<Shared>`, раздаётся в `engine`, `osc` и `gui`:

1. **`config: ConfigHandle`** — `RwLock<Arc<Config>>` + `version: AtomicU64`.
   - Чтение (`load()`) — короткий read-lock + `Arc::clone`, без копирования `Config`.
   - Запись (`store(Config)`) — подменяет `Arc`, инкрементит `version` (Release).
   - `engine` отслеживает `version` (Acquire) для пересборки фильтров.
2. **`metrics: MetricsDoubleBuffer`** — 2 слота `[Mutex<Metrics>; 2]` + `write_idx: AtomicUsize`.
   - `engine` пишет в `slots[write_idx]`, затем переворачивает `write_idx = 1 - idx` (`Release`).
   - `gui` читает из `slots[1 - write_idx]` (`Acquire`) через `copy_latest(&mut self.display_metrics)` — переиспользует буфер, избегая аллокаций спектра (`[f32; 256]`).
   - Счётчики OSC (`osc_send_ok`, `osc_send_err`, `osc_bundle_seq`, `osc_jitter_ms`, `osc_send_latency_ms`, `osc_last_error`) и `engine_error` хранятся отдельно (атомики / маленькие `Mutex`) и подмешиваются методом `merge_osc_fields` при `publish` и `copy_latest`.
3. **`osc_out: OscDoubleBuffer`** — аналогичный double-buffer для `Arc<OscSnapshot>`.
   - `engine` публикует последний снимок.
   - `osc` берёт `Arc::clone` без копирования `Vec<OscChannel>`.
4. **`trigger_queue: TriggerQueue`** — `Mutex<Vec<TriggerPulse>>`.
   - Нужна, чтобы при `compute_rate_hz > osc_rate_hz` не терялись одиночные фронты `trigger4k..16s`.
   - `engine` пушит туда `snapshot.pulses` (если `!immediate_triggers`), `osc` делает `drain()` на каждом тике.
5. **`timeline: Timeline`** — общий `origin: Instant` + счётчики `compute_tick` и `osc_tick` (`AtomicU64`).
   - Если включён `osc.phase.sync_timeline`, оба потока считают следующий дедлайн от общего `origin + n / rate`, чтобы не копить дрейф сна.
   - `mono_secs()` — монотонное время от старта, пишется в `OscSnapshot.t_mono` и используется для расчёта `osc_send_latency_ms = send_mono - t_mono`.
6. **`logs: Arc<LogBus>`** — та же шина, что в глобальном `diag::LOG`.
7. **`running: AtomicBool`** — флаг жизни; `main` выставляет `false` после закрытия окна `eframe` и джойнит `engine_handle` и `osc_handle`.
8. **`restart_audio: AtomicBool`** — выставляется из GUI по кнопке «применить (restart)» или при загрузке пресета. `engine` делает `swap(false, AcqRel)` в начале тика.

### Устойчивость к паникам (poison recovery)

- Все `Mutex` и `RwLock` в `shared.rs` и `diag.rs` захватываются через `lock_or_recover` / `read_or_recover` / `write_or_recover` — при poisoned lock логируется warning и возвращается `poisoned.into_inner()`.
- `engine::spawn` оборачивает `run()` в `std::panic::catch_unwind`: при панике в движке ошибка пишется в `diag` и `shared.metrics.note_engine_error(...)`, чтобы GUI показал причину вместо молчаливо застывших метров. (Поток `osc` в `catch_unwind` не обёрнут.)

## Жизненный цикл

### Старт (`main.rs`)
1. Проверка CLI-флагов: `--probe-input [dev]` или `--list-devices` -> выполнение и выход без GUI.
2. Создание `LogBus::new(2000)` + `diag::init(...)`.
3. Попытка загрузить `preset.ron` из CWD; при ошибке — warning + `Config::default()`.
4. `Shared::new(config, logs)`.
5. `engine::spawn` и `osc::spawn`.
6. `eframe::run_native("bitbybeat", 1200x820)`.
7. После закрытия окна: `running = false`, `join()` на `engine` и `osc`.

### Рестарт аудио (`engine.rs:125-145`)
Когда `shared.restart_audio` сработал:
1. Старые `audio` (RAII `Drop`: останавливает `cpal::Stream` или убивает `parec` + join reader-потока) и `consumer` заменяются новыми из `open_audio()`.
2. `band_bank.redesign(...)` под новый `sample_rate`.
3. Сбрасываются в `default()`: `kick_det`, `snare_det`, `rythm_det`, `kick_counts`, `snare_counts`, `trigger_state`.
4. `shared.timeline.reset()` — обнуляет `compute_tick` и `osc_tick` (но НЕ `origin`!).
5. **Не сбрасываются**: `controller` (stateful `Lag`), `spectrum` (кольцо FFT), `fms_smooth`/`sms_smooth`, `flux_peak`, `frame_id`.

### Обновление конфига из GUI
- GUI держит свою локальную копию `cfg_edit: Config` и `saved_baseline: Config`.
- Смена аудиовхода (`AudioInputKey`: `source`, `device`, `pulse_source`, `channels_pick`) не перезапускает звук сама — подсвечивается мигающая кнопка «применить (restart)».
- Остальные настройки попадают в `shared.config` через `commit_config()`, когда выставлен `self.config_dirty` (см. нюанс про центральную панель в [gotchas.md](gotchas.md)!).
- При любом изменении `config.version()` в `engine`:
  - `warn_incomplete_config(&cfg)` (если полос или детекторов < 3),
  - `band_bank.redesign(&cfg.bands, sample_rate)`.
- В `osc`: на каждом тике читается `shared.config.load()`. Если сменилась строка `"{transport:?}:{host}:{port}"` — переподключается `OscSender`. Если `osc.enabled == false` — дропает `sender`, чистит `pending_triggers` и `trigger_queue`.
