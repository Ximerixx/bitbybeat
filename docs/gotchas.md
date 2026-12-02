# Gotchas — неочевидные нюансы, странности и грабли

Собрано прямым чтением кода (`v1.2.1`). Иметь в виду перед любыми правками или дебагом.

> **Обновление в `v1.3.1`:** пункты **1** (мёртвый UI/поля `rythm` убраны), **3** (коммит по `last_committed` + клавиатура), **4** (`band_bank.redesign` только по сигнатуре фильтров), **5** (`TriggerPulse` для `kick`/`snare`/`rythm`, нет дублей и повторов `immediate_triggers`), **6** (`Timeline` без сна/штормов) и **10** (лупа `InputGain` на `raw_input_rms`, `Spectrum` -> `fms`, `poster` `use_high_alt`, `SmoothFilter` на `f64`) **исправлены**. Актуальными особенностями дизайна остаются: **2** (`control_rms` no-op в `ControlCfg` ради совместимости RON), **7** (детекторы читают `brms` до `gain`/`add`/`smooth`), **8** (компрессор с `ratio < 1` — экспандер), **9** (`rolloff / 6` биквадов), а также `windows_subsystem = "windows"` на Windows.

## 1. Адаптивный порог `rythm` считается, но НЕ применяется
- В `control.rs` честно считаются `rythm_x` и `rythm_thresh` (`rythm_map` -> `rythm_sigmoid`).
- В `engine.rs:201-204` при `cfg.control.enabled` подменяются **только** `kd.threshold` и `sd.threshold`; `rd.threshold` остаётся ручным из `cfg.detectors[2].threshold`.
- В `gui.rs:999` это учтено (`let manual = !control_on || idx == 2;`), но в блоке адаптива и на плакате крутилки `rythm_map`/`rythm_sigmoid` присутствуют и их выход отображается в правой панели (`thr: ... rythm ...`).

## 2. `cfg.control.control_rms = false` сейчас ничего не меняет
- `engine.rs:174-177` передаёт в `controller.step` уже посчитанный `input_rms = rms_power(&frame)` (всегда `>= 0`).
- В `control.rs:33`: `let level = if cfg.control_rms { input_rms } else { input_rms.abs() };` — обе ветки дают одно и то же число.

## 3. Центральная панель GUI коммитит конфиг только на отпускание мыши!
- В `gui.rs:1133`:
  ```rust
  if self.config_dirty || ctx.input(|i| i.pointer.any_down()) {
      self.commit_config();
  }
  ```
  Но внутри `commit_config()` (строка 103) стоит `if self.config_dirty { ... }`, так что `pointer.any_down()` само по себе ничего не коммитит.
- При этом виджеты в `CentralPanel` (`gui.rs:959-1083`: полосы, детекторы, адаптив) **не вызывают** `self.mark_dirty()` на `.changed()` (даже `let _ = probe::mapper_ui(...)` отбрасывает `bool`!).
- В итоге правки в центральной панели попадают в `shared.config` только через `handle_undo_input` на `pointer.any_released()` (`gui.rs:154-158`).
- **Следствия**:
  1. Во время перетаскивания слайдеров в центральной панели движок НЕ видит изменений в реальном времени (в отличие от левой панели, тулбара, лупы и плаката).
  2. Если ввести число в `DragValue` центральной панели с клавиатуры (клик -> отпустил -> ввёл цифры -> Enter), `on_pointer_released` уже отработал до ввода, и изменение не закоммитится в `shared.config` до следующего клика мышью!

## 4. Любое изменение `Config` сбрасывает состояние фильтров полос
- В `engine.rs:148-153` при любом инкременте `config.version()` вызывается `band_bank.redesign(&cfg.bands, sample_rate)`.
- `BandProcessor::redesign` создаёт новый `BiquadCascade` с нулевыми `x1, x2, y1, y2`.
- Т.е. даже изменение `gui_rate_hz`, `osc.port` или галочки `osc_channels` вызывает кратковременный щелчок/сброс состояния биквадов полос.

## 5. `TriggerQueue` и квантование работают только для `trigger4k..16s`, НЕ для `/kick`, `/snare`, `/rythm`
- В `osc_map.rs:112-135` `TriggerPulse` создаются только для 6 счётчиков долей (`trigger4k/8k/16k`, `trigger4s/8s/16s`).
- Сами `/kick`, `/snare`, `/rythm` живут только в `snapshot.channels`.
- **Следствие**: при дефолтных частотах `compute = 120 Гц`, `osc = 60 Гц` и выключенном `trigger_hold_enabled` однокадровый импульс `/kick`, `/snare` или `/rythm` (длится 8.3 мс) может **пропасть** между тиками OSC (16.7 мс)! Если нужна гарантированная доставка `/kick`/`/snare`/`/rythm` на 60 Гц OSC — включать `trigger_hold_enabled` с `trigger_hold_s >= 1/osc_rate_hz` (или уравнивать частоты).
- Также при `immediate_triggers == true`: `engine` не пушит в `trigger_queue`, а `osc` берёт `snapshot.pulses` из `osc_out.latest()` — тогда при `compute > osc` можно пропустить импульс, а при `osc > compute` отправить его несколько раз подряд!
- И при отправке созревшего `TriggerPulse` из очереди (`osc.rs:139-163`): если `channels_for_send` уже положил `("/trigger4k", 0.0)` в этот bundle, то в конец того же bundle добавится второй пакет `("/trigger4k", 1.0)`.

## 6. Смена `compute_rate_hz` / `osc_rate_hz` при `sync_timeline == true`
- `Timeline` (`shared.rs:334-342`) считает дедлайн как `origin + tick_count / rate_hz`.
- Если программа уже проработала, скажем, 10 минут (большой `tick_count`), и пользователь сдвинул слайдер `compute_rate_hz` или `osc_rate_hz`:
  - При **увеличении** частоты `n / new_rate` улетает в прошлое -> поток крутится в плотном цикле без `sleep`, пока счётчик не догонит текущее время (скачок CPU + шквал OSC-пакетов!).
  - При **уменьшении** частоты `n / new_rate` улетает в будущее -> поток засыпает надолго (вплоть до минут!), и анализ/OSC «зависают» до рестарта аудио (`timeline.reset()`).
- При `restart_audio` вызывается `timeline.reset()`, который сбрасывает счётчики в `0`, но `origin` остаётся старым -> после рестарта `origin + 1/rate` снова в прошлом, пока счётчики не догонят время от старта программы! *(Потенциально опасная вещь при долгой работе + рестарте аудио!)*

## 7. Детекторы читают `brms` (ДО порога/гейна/add/smooth полосы)
- `engine.rs:210-211`: `kick` получает `brms[0]` (`low_rms * pregain`), `snare` получает `brms[2]` (`high_rms * pregain`).
- Крутилки полосы `threshold`, `gain`, `add`, `smooth_s` и адаптивные `low_gain`/`mid_gain`/`high_gain` влияют **только** на OSC `/low`, `/mid`, `/high` (и лампы LOW/MID/HIGH), но **НЕ** на срабатывание `kick`/`snare`!
- В `gui.rs:237` старый tooltip на `band.gain` ошибочно упоминает «легче срабатывает детектор» — не верить ему, верить `engine.rs:210` и `gui.rs:889`.

## 8. `Compressor` при `ratio < 1` — это экспандер
- Дефолт из TD-дампа: `ratio = 0.638`. Формула `over^(1/ratio - 1)` при `ratio < 1` даёт положительную степень и **усиливает** пики (в пределах `±36 дБ`, `MAX_COMP_GAIN = 64.0`). Это намеренное соответствие TD `audiodyna`, не баг.
- Компрессор без огибающей (мгновенный по-сэмпловый шейпер).

## 9. `BiquadCascade`: число секций `rolloff_db_oct / 6`
- Один RBJ-биквад — фильтр 2-го порядка (12 дБ/окт для LP/HP). Формула `((rolloff / 6.0).round()).clamp(1, 8)` даёт в 2 раза более крутой спад (напр., `20 dB/oct` -> 3 биквада = 6-й порядок = 36 дБ/окт). Порт поведения прототипа (`md_plans/09 C14`).

## 10. Мелкие нюансы в `probe.rs` и `dsp.rs`
- `ProbeId::InputGain` в `live()` показывает `(m.input_rms, input_gain.apply(m.input_rms))`, хотя `m.input_rms` в `engine.rs:173-175` измерен уже **после** `apply_input_gain` (то есть в лупе гейн применяется к RMS второй раз).
- `ProbeId::Spectrum` в `plot_io` рисует `centroid` на обоих графиках (`map_out` возвращает `x`), хотя в заголовке `live()` показывает `(centroid, fms)`.
- На плакате (`probe::poster`, строка 672) узел `5c. gain high` всегда крутит `cfg.control.high_gain`, игнорируя `use_high_alt`.
- `SmoothFilter` поддерживает бегущую сумму `self.sum += x; self.sum -= old;` в `f32` — на часах непрерывной работы может накапливать микроскопический дрейф ошибки округления.
- В `main.rs:4`: `#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]` — в релизном `.exe` на Windows консольный вывод (`--list-devices`, `--probe-input`) не будет виден в cmd, если не перенаправить stdout или не собрать debug.
