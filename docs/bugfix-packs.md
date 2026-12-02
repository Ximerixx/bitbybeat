# Паки исправлений (разбивка для параллельной работы агентов)

Все найденные проблемы из [`bugs-and-audit.md`](bugs-and-audit.md) разделены на **3 независимых пака** с нулевым пересечением файлов, чтобы 3 воркера могли спокойно пилить параллельно в своих `git worktree`, а затем координатор собрал всё без конфликтов.

## Общие правила для каждого воркера

1. **Строгий скоуп файлов**: трогать ТОЛЬКО файлы, перечисленные в своём паке! Если кажется, что нужно поправить чужой файл — не трогать, а записать заметку координатору на шаг интеграции.
2. **Отдельная ветка**: сразу в начале работы выполнить `git checkout -b <branch_name>`.
3. **1 баг/задача = тесты + отдельный коммит**:
   - на каждый пункт пишем юнит-тесты;
   - прогоняем `cargo test` и убеждаемся, что всё зелёное;
   - делаем отдельный атомарный `git commit` только по файлам этой задачи (если несколько задач в одном файле — аккуратно коммитим последовательно после каждого шага).
4. **Стиль commit-сообщений**: откровенно неформальный, живой, разговорный русский (в духе самого репо: можно с юмором, сленгом, матом — без оскорблений людей).
5. **Финальная проверка перед отчётом**: `cargo test` и `cargo clippy --all-targets`. GUI не запускать.

---

## Пак 1 — Движок, DSP и общая память (`fix/pack-1-engine-dsp`)

**Файлы пака (и ТОЛЬКО они):**
- `src/shared.rs`
- `src/dsp.rs`
- `src/engine.rs`
- `src/control.rs`

### Задачи и коммиты

1. **`Timeline`: убрать зависание на минуты и CPU-шторм при смене rate / `restart_audio`** (`src/shared.rs`)
   - Заменить `compute_tick` / `osc_tick: AtomicU64` на `compute_next: Mutex<Option<Instant>>` и `osc_next: Mutex<Option<Instant>>` (через `lock_or_recover`).
   - Публичный API `Timeline` (`pub origin: Instant`, `mono_secs()`, `next_compute_deadline(rate_hz)`, `next_osc_deadline(rate_hz)`, `reset()`) сохранить 1-в-1.
   - В `advance_deadline`: `dt = 1.0 / (rate_hz as f64).max(1e-3)`. Если `Some(prev)`: `cand = prev + dt`; если `cand + dt < now` или `cand > now + dt * 2`, переякорить в `now + dt`, иначе вернуть `cand`. Если `None`: вернуть `now + dt`.
   - `reset()` обнуляет оба `Mutex<Option<Instant>>` в `None` (`origin` остаётся монотонным).
   - **Тесты**: монотонность дедлайнов; резкое снижение частоты не уводит дедлайн далеко в будущее (`<= now + dt * 2`); повышение частоты не уводит в прошлое; `reset()` после паузы якорится около `now`; переживает отравленный mutex.

2. **`osc_last_error` сбрасывается после `record_osc_ok` + `raw_input_rms` в `Metrics`** (`src/shared.rs`, `src/engine.rs`)
   - В `MetricsDoubleBuffer::record_osc_ok` очищать `osc_last_error` (`*lock_or_recover(&self.osc_last_error, "osc_last_error") = None;`).
   - В `Metrics` добавить `pub raw_input_rms: f32` (default `0.0`, копировать в `copy_from`).
   - В `src/engine.rs` вычислять `raw_input_rms = rms_power(&frame)` **до** `apply_input_gain` (но после компрессора, либо до обоих — главное до `apply_input_gain`, чтобы в лупе `InputGain` не было двойного гейна).
   - **Тесты**: `record_osc_err` -> `record_osc_ok` очищает `osc_last_error`; `raw_input_rms` корректно публикуется и копируется через `copy_latest`.

3. **`SmoothFilter` без OOM/дрейфа + удаление мёртвого `BandProcessor::process_block`** (`src/dsp.rs`)
   - В `SmoothFilter`: перейти на `sum: f64`, зажать `width_s` в `0.0..=30.0`, `target_len` в `1..=16_384`, при пустом `buf` сбрасывать `sum = 0.0`.
   - Удалить мёртвый `#[allow(dead_code)] pub fn process_block` из `BandProcessor`.
   - **Тесты**: отрицательный и гигантский `width_s` не паникуют и ограничивают буфер `<= 16_384`; после огромного импульса и серии нулей сумма/выход сходятся в `0.0` без дрейфа.

4. **Убрать пустые тики в `engine.rs` (фиксированный `HOP_SIZE = 256`)** (`src/engine.rs`)
   - Накапливать сэмплы в `accum: Vec<f32>` и прогонять анализ ровными шагами по `HOP_SIZE = 256` сэмплов (`hop_dt = HOP_SIZE as f32 / sample_rate.max(1.0)`), до 8 хопов за один тик; при переполнении `accum > 8192` подрезать самые старые сэмплы.
   - Если `audio.is_some()` и накоплено `< HOP_SIZE` (пустой тик между пачками драйвера/parec): НЕ кормить нули в `BandBank` / `Controller` / `BeatDetector`! Хранить последние `input_rms`, `raw_input_rms`, `brms`, `levels`, `ctl`, `detect`, `gate`; затухать только `*_env`; мгновенные однокадровые триггерные импульсы (`kick.1` при выкл. hold, `k4/8/16`, `s4/8/16`) на пустом тике сбрасывать в `0.0`.
   - Если за тик прогнано несколько хопов: защёлкивать (`max` / OR) импульсы триггеров (`kick.1`, `snare.1`, `rythm.1`, `k4/8/16`, `s4/8/16`) по всем хопам тика, чтобы ни один удар не потерялся.
   - Если `audio.is_none()`: плавно занулять как раньше.
   - Вынести чистый хелпер для буферизации/нарезки хопов и объединения триггеров.
   - **Тесты**: пустой тик не роняет `gate`/`brms` в 0; пачка из 3 хопов не теряет импульс на первом хопе; неполный остаток `< HOP_SIZE` доживает до следующего тика.

5. **Не пересобирать `BandBank` на не-фильтровые изменения конфига** (`src/engine.rs`)
   - Вынести `band_filter_key(bands: &[BandCfg], sample_rate: f32)` (учитывает только `kind`, `cutoff_hz`, `rolloff_db_oct`, `resonance`, `sample_rate`).
   - Вызывать `band_bank.redesign(...)` только при смене этого ключа, а не на любое изменение `config.version()`.
   - **Тесты**: изменение `osc.port`, `gui_rate_hz`, `band.gain`, `band.add` не меняет ключ; изменение `cutoff_hz`, `kind`, `rolloff_db_oct`, `resonance` или `sample_rate` меняет ключ.

6. **`prefer_monitor: true` на старте** (`src/engine.rs`)
   - Вынести хелпер `resolve_preferred_input(input: &InputCfg, pulse_sources: &[audio::PulseSource], loopback_ok: bool) -> (Option<String>, Option<String>)`: если `prefer_monitor && device.is_none() && pulse_source.is_none()`, брать первый `is_monitor` из `pulse_sources`, иначе при `loopback_ok` брать `device = Some("loopback:")`, иначе `(None, None)`. Вызвать в `open_audio`.
   - **Тесты**: 4 сценария — найден Pulse monitor, Windows loopback при отсутствии Pulse, `prefer_monitor: false`, явно заданное устройство.

---

## Пак 2 — Аудиоввод, OSC и лог-шина (`fix/pack-2-audio-osc`)

**Файлы пака (и ТОЛЬКО они):**
- `src/audio.rs`
- `src/osc.rs`
- `src/osc_map.rs`
- `src/diag.rs`

### Задачи и коммиты

1. **Аудиоввод: логирование смерти `parec`, `--latency-msec=10`, форматы `cpal`** (`src/audio.rs`)
   - В `open_pulse`: поменять `--latency-msec=20` на `--latency-msec=10`; открыть `stderr(Stdio::piped())`; если reader вышел из цикла при `!stop2.load(Ordering::Relaxed)`, прочитать stderr и залогировать `diag::error("audio", ...)` о неожиданном завершении `parec`.
   - В `open_cpal`: добавить `SampleFormat::I32`, `F64`, `I8`, `U8` через чистые функции конвертации (`i16_to_f32` с `/ 32768.0`, `i32_to_f32`, `u16_to_f32`, `i8_to_f32`, `u8_to_f32`).
   - **Тесты**: граничные значения (`MIN`, `0`, `MAX`) для всех функций конвертации + `mono_pick_map`.

2. **Удаление `OscChannelKind` + `TriggerPulse` для `kick`/`snare`/`rythm`** (`src/osc_map.rs`, обновить импорт/инициализацию в тесте `src/osc.rs`)
   - Удалить `OscChannelKind` и поле `kind` у `OscChannel` (поправить тесты в `osc_map.rs` и `osc.rs`).
   - В `build_snapshot`: отслеживать фронты `prev_triggers.rising` для `kick`, `snare`, `rythm` и класть их в `snapshot.pulses`, чтобы однокадровые удары не пропадали при `compute > osc`.
   - **Тесты**: `kick`/`snare`/`rythm` порождают `TriggerPulse` только на фронте; адреса уникальны.

3. **OSC: без дублей в bundle, без задержки `kick`/`snare`/`rythm` фазой, без повторов `immediate_triggers`** (`src/osc.rs`)
   - Разделить `is_quantized_trigger(addr)` (`trigger4k/8k/16k`, `trigger4s/8s/16s`) и базовые `kick`/`snare`/`rythm` (не ждут фазовую сетку, уходят на ближайшем тике OSC).
   - В `build_bundle_packets`: при срабатывании `TriggerPulse` обновлять уже добавленный пакет `sent` на `1.0` in-place вместо вставки второго пакета с тем же адресом.
   - В `osc::run`: вынести хелпер отслеживания `last_immediate_frame_id` — при `immediate_triggers == true` импульсы одного `snapshot.frame_id` не шлются повторно, когда `osc_rate > compute_rate`.
   - **Тесты**: нет дублей адреса в bundle; `kick` уходит сразу независимо от `beat_phase`; `trigger4k` ждёт свою фазу; `immediate_triggers` не дублирует один `frame_id`.

4. **OSC TCP реконнект, backoff и подавление шторма ошибок/модалки** (`src/osc.rs`)
   - При ошибке отправки по TCP (в обоих режимах bundle и non-bundle) сбрасывать `sender = None` (`should_drop_sender_on_err`).
   - При ошибке `connect` ставить backoff `1 сек` (не долбить сокет 60 раз/сек).
   - Вынести структуру `OscErrorGate`: `diag::error("osc", ...)` (поднимает модалку) вызывается только на первой ошибке или смене текста, а при последующем успехе сбрасывается и пишет `diag::info("osc", "связь восстановлена")`.
   - **Тесты**: `OscErrorGate` (повтор той же ошибки глушится, новая проходит, после `on_ok` снова проходит); `should_drop_sender_on_err` для TCP и UDP.

5. **Версионирование `LogBus` для кеша консоли** (`src/diag.rs`)
   - Добавить `version: AtomicU64` в `LogBus`, инкрементить в `push` и `clear`, добавить `pub fn version(&self) -> u64`.
   - **Тесты**: `version()` увеличивается при `push` и `clear`.

---

## Пак 3 — GUI, лупа/плакат, пресеты и конфиг (`fix/pack-3-gui-probe-preset`)

**Файлы пака (и ТОЛЬКО они):**
- `src/gui.rs`
- `src/probe.rs`
- `src/preset.rs`
- `src/config.rs`

### Задачи и коммиты

1. **Чистка `config.rs` + доработки `preset.rs`** (`src/config.rs`, `src/preset.rs`)
   - Удалить мёртвый `Toggle::on` из `src/config.rs` (все поля `Config` сохранить для совместимости с пресетами).
   - В `src/preset.rs`: добавить `UndoStack::record_change(&mut self, before: Config, after: &Config) -> bool` (для клавиатурных правок) и `list_preset_files() -> Vec<String>` (`preset.ron` + `presets/*.ron`, отсортировано).
   - **Тесты**: `record_change` (игнорирует неизменный конфиг, чистит `future`, соблюдает `UNDO_MAX`) и `list_preset_files`.

2. **GUI: защита от нестандартного числа полос + живой коммит + `host_edit` без модалки при наборе** (`src/gui.rs`)
   - В цикле полос: если `bands.is_empty()` — показать текст вместо `ui.columns(0, ...)`; для гейна использовать `live_gains.get(i).copied().unwrap_or(1.0)` (вынести хелперы и покрыть тестами).
   - Заменить `config_dirty` на `last_committed: Config`: в конце `update()` если `self.cfg_edit != self.last_committed`, коммитить в `shared.config`, а если указатель не зажат (`!any_down` и не идёт drag), писать клавиатурную правку через `undo.record_change(prev, &self.cfg_edit)`.
   - Для `osc.host` завести `host_edit: String` (синхронизировать при load/undo/redo/reset), применять в `cfg_edit.osc.host` только по `Enter` или `lost_focus()`.
   - **Тесты**: хелперы `band_ui` (0, 2, 3, 5 полос).

3. **GUI: фикс 4 Гц троттлинга, `Ctrl+Z` в `TextEdit` и мутации `try_autosave`** (`src/gui.rs`)
   - Исправить `||` на `&&` через тестируемый хелпер `repaint_period_s(focused: Option<bool>, minimized: Option<bool>, gui_rate_hz: f32) -> f32`.
   - Пропускать `Ctrl+Z`/`Ctrl+Y` при `ctx.wants_keyboard_input()`.
   - В `try_autosave`: убрать `dt: f32`, клонировать `self.cfg_edit` перед `normalize_known(...)`, чтобы `preset_dirty()` не ломался.
   - **Тесты**: `repaint_period_s` (активное окно, в фоне `focused: Some(false)`, свёрнутое, Wayland `minimized: None` + `focused: Some(false)`).

4. **GUI: скролл панелей/тулбара, диапазоны `DragValue`, `channels_pick`, тултипы, пресет-UX, чистка мёртвого UI** (`src/gui.rs`)
   - Добавить `egui::ScrollArea::vertical()` в `SidePanel::left` и `SidePanel::right`, горизонтальный скролл (или компактный перенос) в `toolbar`.
   - Задать `.range(...)` на всех `DragValue` (`cutoff_hz` `20..=20000`, `rolloff_db_oct` `6..=48`, `resonance` `0.1..=20`, `retrigger_s` `0..=5`, `hysteresis` `0..=1`, `trigger_hold_s` `0..=5`, `port` `1..=65535`).
   - При смене `cfg.input.device` очищать `channels_pick`; показывать выбор каналов и при `device: None` (по `m.device_name` из `self.devices`).
   - Исправить ложные тултипы (`band.gain`, `quantize_triggers`).
   - Скрыть мёртвые контролы: `control_rms`, секцию `rythm_map`/`rythm_sigmoid` + `sig_win[2]` + `rythm_thresh` в правой панели, `Source::File` (оставить варнинг, только если загружен пресет с `Source::File`).
   - Пресеты: комбобокс из `list_preset_files()`, кнопка «сброс (дефолт)», кнопка «восстановить autosave» (если файл существует).
   - Консоль: убрать пустые `if ...changed() {}`, добавить кеширование списка записей (внутри `App`, потом на интеграции переключим на `logs.version()`), фильтр по `target` и кнопку «копировать». Убрать лишний `spectrum_plot.clone()`.

5. **Лупа и плакат (`src/probe.rs` + вызовы в `src/gui.rs`)**
   - В `ProbeHistory`: добавить `fms: VecDeque<f32>`, убрать мёртвый `rythm_x`. В `plot_io` для `ProbeId::Spectrum` рисовать `centroid` на входе и `fms` на выходе.
   - В `probe::poster`: поддержать `use_high_alt` (чекбокс + переключение `high_gain`/`high_gain_alt`) в `5c. gain high`, добавить чекбоксы `enabled` на кривых `kick`/`snare`, добавить `rolloff`/`Q` на полосах, убрать мёртвые узлы `rythm`.
   - В `probe::popup`: закрывать по `Esc` только при `!ctx.wants_keyboard_input()`.
   - Задать `.range(0.0..=30.0)` на `fms_smooth_s` и `sms_smooth_s`.
   - Удалить мёртвый параметр `entered: &mut bool` / `probe_entered` и закомментированный блок в `probe.rs` (обновить вызовы в `gui.rs`).
   - **Тесты**: `ProbeHistory` сохраняет `fms`, ограничивает длину `HIST`, дедуплицирует по `compute_frame_id`; `live(ProbeId::Spectrum, ...)` возвращает `(centroid, fms)`.

---

## Шаг 2 — Интеграция и гигиена (координатор после мержа веток)

1. `cherry-pick` коммитов Паков 1, 2 и 3 на `master`.
2. Интеграционный коммит:
   - `probe.rs`: подключить `m.raw_input_rms` в `ProbeId::InputGain` и `ProbeHistory` (фикс двойного гейна в лупе) + тест.
   - `gui.rs`: перевести кеш консоли на `logs.version()` из `diag.rs`.
3. Коммит гигиены: убрать `preset_autosave.ron` из git + добавить `*_autosave.ron` в `.gitignore`, поднять `version = "1.2.1"` в `Cargo.toml`, зачистить остатки `clippy`, обновить `docs/bugs-and-audit.md` и `docs/gotchas.md`.
