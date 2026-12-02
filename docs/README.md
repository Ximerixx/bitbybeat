# bitbybeat — заметки по устройству проекта

Агентская/разработческая документация по репозиторию `bitbybeat`. Неформально, но максимально точно по коду.

## Что это

Реалтайм-аудиоанализатор на Rust с GUI (`eframe`/`egui`), который слушает аудиовход (микрофон, линейный вход, системный loopback), режет сигнал на 3 частотные полосы (`low`/`mid`/`high`), считает FFT-спектр и детекторы ударов (`kick`/`snare`/`rythm` + счётчики долей 4/8/16), сам подстраивает гейны/пороги под общую громкость (адаптивный контроллер) и шлёт всё это по OSC (по умолчанию `127.0.0.1:7700`, основная цель — QLC+ и визуалы).

Исторически — порт TouchDesigner-патча `Analysis 2.2` (комментарии в коде ссылаются на `md_plans/*` — их в рабочем дереве нет, они в `.gitignore` и старой истории git).

## Навигация по `docs/`

- [architecture.md](architecture.md) — потоки, `Shared`, double-buffer'ы, тайминги, жизненный цикл, обновление конфига.
- [dsp-and-pipeline.md](dsp-and-pipeline.md) — пошаговый тракт и точные формулы: компрессор, полосы, FFT, адаптив, детекторы, счётчики.
- [audio-and-osc.md](audio-and-osc.md) — захват звука (`cpal` + WASAPI loopback, `parec`/`pactl`), все 17 OSC-каналов, UDP/TCP, квантование по фазе.
- [gui-presets-diag.md](gui-presets-diag.md) — GUI (`egui`), лупа/плакат (`probe.rs`), пресеты/undo/autosave (`preset.rs`), лог-шина (`diag.rs`).
- [gotchas.md](gotchas.md) — **читать перед правками**: скрытые баги, особенности поведения, неочевидные инварианты.
- [detection-improvements.md](detection-improvements.md) — разбор слабых мест текущего детектирования и план улучшений (fixed hop, SuperFlux, transient ODF, snare flatness, adaptive median, PLL beat tracker).
- [superflux-and-testing-ideas.md](superflux-and-testing-ideas.md) — как устроен `Transient (SuperFlux + PLL)`, идея процедурного `Club Torture Test` и эталонного тестирования на FLP / DAW-стемах.
- [calib_refaq/](calib_refaq/) — архитектура и спецификация подсистемы автокалибровки тракта площадки (XR18 / микрофон ноутбука).
- [bugs-and-audit.md](bugs-and-audit.md) — полный аудит багов (критические/функциональные/probe), UI/UX-дефектов, пробелов функционала и мёртвого кода.
- [bugfix-packs.md](bugfix-packs.md) — нарезка всех фиксов на 3 независимых пака с нулевым пересечением файлов для параллельных агентов.

## Карта `src/`

| Файл | Строк | Роль |
|---|---:|---|
| `src/main.rs` | ~133 | Точка входа, CLI (`--list-devices`, `--probe-input`), загрузка `preset.ron`, спавн `engine` + `osc`, запуск `eframe`. |
| `src/config.rs` | ~524 | Все структуры конфига (сериализация в RON через `serde` + `ron`), дефолты из дампа TD, `GainCfg`, `SigmoidCfg`, `SpectralCfg`. |
| `src/shared.rs` | ~532 | Межпоточное состояние `Shared`: `ConfigHandle`, `MetricsDoubleBuffer`, `OscDoubleBuffer`, `Timeline`, `TriggerQueue`, poison-recovery. |
| `src/audio.rs` | ~545 | Ввод звука: `cpal` (входы + WASAPI loopback на Windows) и `parec`/`pactl` (Pulse/PipeWire на Linux), даунмикс в моно, `channels_pick`. |
| `src/dsp.rs` | ~312 | `BandBank`, `BandProcessor`, RBJ `Biquad`/`BiquadCascade`, `SmoothFilter` (boxcar), `Lag` (с лимитом ускорения), `Spectrum` (FFT 1024 + flux/centroid/energy). |
| `src/control.rs` | ~60 | Адаптивный контроллер: `input_rms -> corr_gain -> Lag ->` гейны полос + пороги детекторов через мапперы и сигмоиды. |
| `src/detect.rs` | ~243 | `BeatDetector` (порог, гистерезис, retrigger cooldown, trigger hold) и `BeatCounter`/`CounterBank` (делители 4/8/16 + фаза 0..1). |
| `src/engine.rs` | ~432 | Рабочий поток анализа (`compute_rate_hz`, дефолт 120 Гц): вычитка ringbuf, прогон DSP/адаптива/детекторов, публикация `OscSnapshot` и `Metrics`. |
| `src/osc_map.rs` | ~247 | Сборка `OscSnapshot` из `AnalysisFrame`, список `OSC_CHANNEL_LIST` (17 адресов), детекция фронтов `trigger*`, фильтрация каналов и clip ≥ 0. |
| `src/osc.rs` | ~400 | Рабочий поток OSC (`osc_rate_hz`, дефолт 60 Гц): UDP/TCP, сборка bundle/сообщений, фазовое квантование и очистка протухших импульсов. |
| `src/gui.rs` | ~1143 | Главное окно `egui`: тулбар, лампы, левая/центральная/правая панели, консоль, выбор OSC-каналов, throttling репейнта. |
| `src/probe.rs` | ~720 | Интерактивная «лупа» (график вход/выход + крутилки) по ПКМ/кнопке, история `ProbeHistory`, окна сигмоид и плакат «Схема тракта». |
| `src/preset.rs` | ~215 | `UndoStack` (32 шага, привязан к press/release мыши), `AudioInputKey` (когда нужен restart), путь `*_autosave.ron`. |
| `src/diag.rs` | ~229 | Глобальная лог-шина `LogBus` (`OnceLock`, кольцо на 2000 записей), дубль `>= Warning` в stderr, флаг модального окна OSC-ошибок. |

## Зависимости (`Cargo.toml`)

- GUI: `eframe 0.29`, `egui 0.29`, `egui_plot 0.29`
- Аудио: `cpal 0.18` (выбрана 0.18, т.к. в 0.15 были ALSA-паники `get_htstamp`), `ringbuf 0.4`
- DSP: `realfft 3`
- Сеть: `rosc 0.10`
- Конфиги/ошибки: `serde 1`, `ron 0.8`, `anyhow 1`
- Feature `file-input` объявлена в `Cargo.toml`, но реализации файлового декодера пока нет (заглушка).

## Сборка, тесты, CLI

```bash
# Тесты (69 юнит-тестов, проходят без аудиожелеза)
cargo test

# Релиз Linux (нужны libasound2-dev, pkg-config; для системного звука — pulseaudio-utils: parec/pactl)
cargo build --release

# Кросс-сборка Windows .exe с Linux (настроен .cargo/config.toml на mingw-w64)
cargo build --release --target x86_64-pc-windows-gnu

# CLI-режимы (выходят сразу, GUI не поднимают)
./target/release/bitbybeat --list-devices
./target/release/bitbybeat --probe-input              # default input, 3 сек замер RMS/пика
./target/release/bitbybeat --probe-input "pulse:..."  # конкретный pulse source
./target/release/bitbybeat --probe-input "loopback:"  # WASAPI default output loopback (Windows)
```

Пресеты:
- `preset.ron` в текущей рабочей директории загружается автоматически при старте (если нет/битый — `Config::default()`).
- `preset_autosave.ron` пишется раз в 45 сек при несохранённых правках, но **автоматически при старте не читается**.
- `presets/hall.ron` и `presets/headphones.ron` — стартовые шаблоны (проверяются тестом `config::tests::extra_presets_load`).

CI (`.github/workflows/ci.yml`): тесты и сборка на `ubuntu-latest` (Linux + Windows GNU cross) и `windows-latest` (нативные тесты под WASAPI), релизы по тегам `v*` в `release.yml`.
