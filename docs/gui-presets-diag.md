# GUI, лупа/схема, пресеты и диагностика

## GUI (`src/gui.rs`)

Построено на `eframe 0.29` / `egui 0.29` / `egui_plot 0.29`, стартовый размер `1200x820`.

### Управление частотой перерисовки (экономия CPU)
`update()` НЕ перерисовывается на частоте монитора:
- Если окно активно или не свёрнуто (`focused.unwrap_or(true) || !minimized.unwrap_or(false)`): `request_repaint_after(1 / gui_rate_hz)` (дефолт 30 Гц, слайдер `5..=120`, clamp `5..=240`).
- Если окно свёрнуто/в фоне: `4 Гц` (`0.25 с`).
- Точки спектра `spectrum_plot: Vec<[f64; 2]>` пересчитываются только при смене `compute_frame_id`.

### Компоновка окна
1. **Верхний тулбар (`toolbar`)**:
   - Кнопки окон: «Консоль», «OSC каналы», «Схема».
   - `undo` / `redo` (также `Ctrl/Cmd+Z` и `Ctrl/Cmd+Y`).
   - Индикатор `* пресет изменён (не сохранён)` (`cfg_edit != saved_baseline`).
   - `latency_budget_ui`: цветовые светофоры (`ring`, `compute`, `osc`) + числа (`ring %`, `compute ms`, `OSC jitter ms`, `send lag ms`).
   - Счётчики `frame`, `bundleSeq`, `phase`, `OSC ok/err`, последняя ошибка OSC.
2. **Верхняя панель ламп (`lamps`)**:
   - 6 квадратных индикаторов 84×84: `KICK`, `SNARE`, `RYTHM` (от `*_env`), `LOW`, `MID`, `HIGH` (`band_levels / 1.5`).
   - 3 слайдера частот: `анализ, Гц` (`compute_rate_hz`), `OSC, Гц` (`osc_rate_hz`), `окно, Гц` (`gui_rate_hz`).
3. **Левая панель (`left`, 320px)**:
   - Вход/источник: `Source` (`Device`/`File`), `prefer_monitor`, выбор `pulse_source` (показывается, если список не пуст ИЛИ в загруженном пресете уже задан `pulse_source` — чтобы не заблокировать выбор устройства на Windows), выбор `cpal` устройства (задизейблен, пока выбран `pulse_source`), выбор каналов `channels_pick` (если у cpal-устройства > 1 канала), «обновить списки», мигающая при `audio_pending()` кнопка **«применить (restart)»**.
   - Пре-обработка: компрессор (с жёлтым предупреждением при `ratio < 1`), `input_gain`, `dsp_rmspower` + `dsp_gain`.
   - Калибровка спектра (`probe::spectral_ui`).
   - Настройки OSC: `enabled`, `UDP/TCP`, `host`, `port`, `bundle`, `bundle_meta`, `clip_levels_at_zero`, кнопка «какие каналы слать...», сворачиваемая секция `фаза / синхронизация`.
   - Путь пресета (`preset.ron`), кнопки «сохранить пресет» / «загрузить», предупреждение об autosave.
4. **Правая панель (`right`, 340px)**:
   - Инфо об устройстве, `sr`, числе активных OSC-каналов, `beat_phase`, позиции в такте (`kick X/4 snare Y/4`), ошибки.
   - Метры: `input rms`, `low/mid/high`, `kick/snare/rythm in` с подсветкой превышения порога, текстовые `gate/trig/flux`, `centroid/fms/sms`.
   - График FFT-спектра (`egui_plot`, первые 256 бинов).
   - Текущие выходы адаптива (`L/M/H` гейны, пороги, `lag`).
5. **Центральная панель (`CentralPanel`, прокручиваемая)**:
   - **Полосы** (3 колонки side-by-side): `active`, `cutoff_hz`, `rolloff_db_oct`, `resonance`, `pregain`, `threshold`, `gain` (при включённом адаптиве — серый слайдер базы + жёлтый прогрессбар живого значения), `add` (с предупреждением при `< 0`), `smooth_s`.
   - **Детекторы** (`kick`, `snare`, `rythm`): `active`, `threshold` (серый при адаптиве для `kick`/`snare`, всегда активный для `rythm`), `retrigger_s`, `hysteresis`, `trigger_hold`.
   - **Адаптив**: `enabled`, `control_rms`, `corr_gain`, сворачиваемые `инерция громкости` (`Lag`), `гейны полос от громкости` (`low/mid/high/high_alt`), `пороги kick/snare/rythm` (мапперы + мини-графики сигмоид с кнопкой «окно»).

### Модалки и дополнительные окна
- **Ошибка OSC**: поднимается из `shared.logs.take_osc_error_dialog()`, с кнопками «OK» и «Консоль».
- **Закрытие с несохранённым пресетом**: перехватывает `viewport().close_requested()`, шлёт `CancelClose` и спрашивает «Сохранить / Выйти без сохранения / Отмена».
- **Консоль (`console_window`)**: фильтрация по уровням `debug/info/warning/error`, кнопка «очистить».
- **OSC-каналы (`osc_channels_window`)**: чекбоксы для всех 17 адресов из `OSC_CHANNEL_LIST`, «все вкл», «все выкл», «сохранить пресет».
- **Большие окна сигмоид (`sig_win: [bool; 3]`)**: открываются кнопкой «окно» из блоков сигмоид.

---

## Лупа и плакат-схема (`src/probe.rs`)

Инструмент отладки тракта вживую.

- **Лупа (`ProbeId`, 15 вариантов)**: открывается кнопкой с иконкой лупы или ПКМ (`open_on_right_click`) по любому блоку (мапперы, полосы, lag, сигмоиды, спектр).
  - Показывает 2 графика по времени (`вход` синий, `выход` жёлтый), а под ними — живые крутилки этого же блока.
  - Закрывается крестиком или `Esc` (автозакрытие по уходу мыши закомментировано, `probe_entered` остался от этой идеи).
- **`ProbeHistory`**: кольцевые буферы (`VecDeque`, `HIST = 240` точек) в GUI-потоке (пушится 1 раз на уникальный `compute_frame_id` при каждой перерисовке GUI -> на 30 Гц это ~8 сек истории).
  - Хранит **сырые входы** (`input_rms`, `lag`, `band_rms`, `band_lvl`, `kick_x/snare_x/rythm_x`, `centroid`).
  - Для безпамятных блоков (мапперы, сигмоиды) выходной график пересчитывается через `map_out(id, x, cfg)` прямо по текущим крутилкам, так что эффект кручения виден на всей истории сразу! Для `Band` и `Lag` берутся сохранённые `band_lvl` и `lag`.
- **Плакат «Схема тракта» (`probe::poster`)**: отдельное окно со статичной схемой цепочки (шаги 1..7 -> OSC), на каждом узле можно сразу крутить параметры и вызывать лупу.

---

## Пресеты, Undo/Redo, Autosave (`src/preset.rs`)

- **`AudioInputKey`**: подмножество `InputCfg` (`source`, `device`, `pulse_source`, `channels_pick`). Сравнивается с `audio_applied`, чтобы определять, когда нужна кнопка `restart` (смена `prefer_monitor` или `file_path` рестарта не требует).
- **`UndoStack`**: до `UNDO_MAX = 32` состояний `Config`.
  - Якорь ставится на `pointer.any_pressed()` (если ещё не стоит).
  - На `pointer.any_released()` сравнивает якорь с текущим `cfg_edit`; если изменилось — пушит якорь в `past` и чистит `future`.
  - При загрузке пресета с диска стек очищается (`undo.clear()`).
- **Autosave**:
  - `autosave_path("presets/hall.ron")` -> `"presets/hall_autosave.ron"`.
  - В `App::try_autosave` пишется раз в 45 секунд, если `preset_dirty()`.
  - На старте программы НЕ загружается (только `preset.ron` из CWD).

---

## Диагностика (`src/diag.rs`)

- Глобальный `OnceLock<Arc<LogBus>>`, инициализируется в `main` (`max_entries = 2000`).
- До `init` (например, в юнит-тестах) сообщения уходят прямо в `stderr`.
- После `init`:
  - Все уровни (`Debug`, `Info`, `Warning`, `Error`) пишутся в `VecDeque<LogEntry>` (вытесняя старые при переполнении).
  - В `stderr` дублируются только `level >= Warning` (чтобы не тормозить compute-цикл блокирующим I/O).
  - Если `level == Error && target == "osc"`, выставляется `osc_error_dialog = true` + сохраняется текст, который GUI забирает одноразово через `take_osc_error_dialog()`.
- Формат времени `format_time` — UTC `HH:MM:SS.mmm` от `UNIX_EPOCH`.
