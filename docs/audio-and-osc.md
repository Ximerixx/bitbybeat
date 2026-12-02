# Аудиоввод и OSC-вывод

## Аудиоввод (`src/audio.rs`)

`AudioInput::open(device_name, pulse_source, channels_pick, producer)` выбирает один из двух бэкендов (RAII-структура `Backend`, держится живой в `engine` до закрытия/рестарта):

### 1. PulseAudio / PipeWire (`pulse_source.is_some()`) — приоритетнее `device`
- Работает на Linux (через `pulseaudio-utils`: `pactl` + `parec`; под PipeWire через `pipewire-pulse`).
- Список источников: `list_pulse_sources()` запускает `LC_ALL=C pactl list sources` и парсит `Source #`, `Name:`, `Description:`, `Monitor of Sink:`. Источник считается монитором, если `Monitor of Sink != "n/a"` или имя содержит `.monitor`/`monitor`/`loopback`.
- Захват (`open_pulse`): спавнит дочерний процесс:
  ```
  parec -d <source> --format=float32le --channels=1 --rate=48000 --latency-msec=20 -n bitbybeat
  ```
  Отдельный reader-поток читает `stdout` кусками по 8 КБ, доклеивает неполные 4-байтные границы через `carry` и пушит `f32::from_le_bytes` в `producer.try_push(s)`.
- При `Drop` выставляет `stop`, делает `child.kill()` + `child.wait()` + `handle.join()`.
- **Ограничения**: `sample_rate` всегда `48000` (`PULSE_RATE`), `channels = 1`, `channels_pick` игнорируется.
- Почему `parec`, а не ALSA `pulse` через `cpal`: обход старых паник `cpal` 0.15 на `htstamp` и единственный способ на Linux видеть `.monitor` выходов с человекочитаемыми описаниями.

### 2. CPAL (`pulse_source.is_none()`) — железо + Windows WASAPI loopback
- Хост: `cpal::default_host()` (ALSA на Linux, WASAPI на Windows).
- Перечисление (`list_input_devices`):
  - Берёт `host.input_devices()`, число каналов определяется по `default_input_config()` (а не `supported_input_configs()`, потому что ALSA врёт про 64 канала).
  - На Windows (`loopback_supported() == cfg!(target_os = "windows")`) дополнительно перечисляет `host.output_devices()` с префиксом `LOOPBACK_PREFIX = "loopback:"` и числом каналов из `default_output_config()`.
- Разрешение устройства (`resolve_cpal_device`):
  - `None` -> `default_input_device()` + `default_input_config()`.
  - Обычное имя -> поиск в `input_devices()`.
  - `"loopback:"` (пустой хвост) -> `default_output_device()` + `default_output_config()`.
  - `"loopback:<name>"` -> поиск в `output_devices()` + `default_output_config()`.
  - Когда на Windows WASAPI открываешь output-устройство через `build_input_stream`, `cpal` сам ставит `AUDCLNT_STREAMFLAGS_LOOPBACK`.
  - На не-Windows передача `"loopback:..."` возвращает ошибку с подсказкой выбрать monitor PulseAudio.
- Защиты от кривых драйверов: проверка `channels > 0` (иначе `chunks(0)` паникует) и `sample_rate > 0.0` (иначе NaN в фильтрах).
- Форматы сэмплов: `F32`, `I16` (`s / i16::MAX`), `U16` (`(s / u16::MAX) * 2 - 1`). Остальные — ошибка.
- Даунмикс (`mono_pick` / `mono_pick_map`):
  - `channels_pick` фильтруется по `< ch`.
  - Если пусто — среднее по всем каналам кадра.
  - Иначе — среднее по выбранным 0-based индексам (для многоканальных микшеров/интерфейсов).
- Ошибки потока: `ErrorKind::Xrun` троттлится в лог (1-й и каждый 100-й раз как `warn`), остальные ошибки — сразу `error`.
- Если кольцо переполнено, `producer.try_push(...)` молча отбрасывает сэмпл (без блокировки audio-callback).

### 3. Файловый вход (`Source::File`)
Не реализован: `engine::open_audio` сразу возвращает ошибку `"файловый вход не собран (feature file-input)"`.

---

## OSC-маппинг (`src/osc_map.rs`)

### Все 17 адресов (`OSC_CHANNEL_LIST`)
Все адреса уходят с ведущим `/` (добавляется в `osc.rs::osc_msg`) и одним аргументом `OscType::Float(f32)`:

| Адрес | Тип | Источник в `engine` | Примечание |
|---|---|---|---|
| `/low`, `/mid`, `/high` | Continuous | `levels[0..3]` | После `smooth(clamp((pre - thr)*gain) + add)`. Если `osc.clip_levels_at_zero`, зажимаются `>= 0.0` только на отправке. |
| `/spectralCentroid` | Continuous | `centroid` (0..1) | Ремап `centroid_bins` из `centroid_lo..hi`. |
| `/fmsd` | Continuous | `fms` (0..1) | Быстро сглаженная энергия спектра (0.5 с) -> `fms_lo..hi`. |
| `/smsd` | Continuous | `sms` (0..1) | Медленно сглаженная энергия спектра (10 с) -> `sms_lo..hi`. |
| `/beatPhase` | Continuous | `kick_counts.c4.phase()` | `0.0`, `0.25`, `0.5`, `0.75`. |
| `/kick`, `/snare`, `/rythm` | Trigger | `kick.1`, `snare.1`, `rythm.1` | 0 или 1 (с учётом `trigger_hold` если включён). |
| `/trigger4k`, `/trigger8k`, `/trigger16k` | Trigger | `kick_counts` (mod 4/8/16) | 1 на первом ударе цикла. Также порождают `TriggerPulse` по фронту. |
| `/trigger4s`, `/trigger8s`, `/trigger16s` | Trigger | `snare_counts` (mod 4/8/16) | Аналогично от `snare`. |
| `/dsprms` | Continuous | `dsp_rms` | Добавляется в `snapshot.channels` **только если `cfg.dsp_rmspower == true`**. |

### Опциональные meta-поля (`osc.bundle_meta == true`, дефолт `false`)
Добавляются в начало пакета (для QLC+ лучше оставлять выключенным):
- `/bundleSeq` (`Int`) — монотонный счётчик отправок
- `/bundleTime` (`Float`) — `snapshot.t_mono` (время compute-кадра)
- `/bundleFrame` (`Int`) — `snapshot.frame_id`
- `/bundleSendTime` (`Float`) — `send_mono` (время фактической отправки в OSC-потоке)

### Фильтрация каналов
- `cfg.osc.send_channels: BTreeMap<String, bool>`: если ключа нет -> считается `true` (совместимость со старыми пресетами). При сохранении пресета `normalize_known(OSC_CHANNEL_LIST)` явно прописывает все 17 ключей.
- Исторический фильтр нулей для `OscChannelKind::Trigger` **снят** под QLC+ (триггеры шлются и со значением `0.0`, чтобы QLC+ видел спад).

---

## OSC-поток и транспорт (`src/osc.rs`)

Крутится в отдельном потоке с частотой `osc_rate_hz` (`1..=480`, дефолт 60 Гц).

### Транспорт (`OscSender`)
- **UDP** (дефолт): `UdpSocket::bind("0.0.0.0:0")`, отправка через `socket.send_to(buf, dest)` (без `connect`, важно для QLC+).
- **TCP**: `TcpStream::connect(addr)`, `set_nodelay(true)`. Фрейминг **OSC 1.0 length-prefix**: 4 байта big-endian `u32` длины + payload + `flush()`.
- Переподключение происходит, если `sender.is_none()` или изменился ключ `"{transport:?}:{host}:{port}"`.
- **Bundle vs отдельные сообщения** (`osc.bundle`, дефолт `true`):
  - `true`: всё пакуется в один `OscPacket::Bundle` с timetag **`OscTime::from((0u32, 1u32))`** (OSC immediate — именно его ждут QLC+ и старый alpha, а не NTP wall-clock).
  - `false`: каждый `OscPacket::Message` кодируется и шлётся отдельным `send_raw`.
- При ошибке отправки/подключения: `diag::error("osc", ...)` (что поднимает модалку в GUI!) + инкремент `osc_send_err`. При успехе: `record_osc_ok(seq)`.

### Очередь триггеров и фазовое квантование (`osc.phase`)
Механика работы с `TriggerPulse` (помним: пульсы создаются **только для 6 каналов `trigger4k..16s`**, не для `/kick`/`/snare`/`/rythm`!):
1. На каждом OSC-тике:
   - `pending_triggers.extend(shared.trigger_queue.drain())`
   - Если `immediate_triggers == true`: дополнительно берутся `snapshot.pulses` (при этом `engine` их в `trigger_queue` не клал).
   - `prune_stale_triggers`: удаляет импульсы старше `MAX_PENDING_AGE_FRAMES = 240` compute-кадров (~2 с при 120 Гц) и подрезает очередь до `MAX_PENDING_TRIGGERS = 1024`. При протухании логирует `warn` (на 1-м и каждом 100-м сбросе).
2. В `build_bundle_packets`:
   - Сначала в `packets` кладутся все включённые каналы из `snapshot.channels` (и пишутся в `already`).
   - Затем для каждого `p` в `pending`:
     - если канал выключен в `osc.sends` -> выбросить;
     - если `quantize_triggers && !immediate_triggers`: сравниваются `quantize_phase(p.phase, phase_grid)` и `quantize_phase(snapshot.beat_phase, phase_grid)`. Если разница `> phase_grid * 0.51` -> оставить ждать в `pending`;
     - иначе импульс созрел: если `already[p.address] <= 0.5`, дописывается `osc_float(p.address, 1.0)`, и импульс удаляется из `pending`.

### Телеметрия задержек
- `osc_send_latency_ms = (send_mono - snapshot.t_mono).max(0) * 1000`
- `osc_jitter_ms` = EMA (`0.9 / 0.1`) опоздания пробуждения относительно `deadline`.
