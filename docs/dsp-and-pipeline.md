# DSP-тракт и математика

Порядок обработки одного compute-тика в `engine.rs` (`compute_rate_hz`, по умолчанию 120 Гц, зажато в `30..=480` Гц, `dt = 1.0 / rate`):

```
ringbuf (до 8192 сэмплов f32 mono)
  │
  ├─► [1. Compressor] (опц., по умолчанию OFF)
  │
  ├─► [2. input_gain] (GainCfg, по умолчанию x1)
  │
  ├───────────────────────────────┬───────────────────────────────┬──────────────────────────────┐
  ▼                               ▼                               ▼                              ▼
[3. input_rms]                [4. BandBank ×3]               [5. Spectrum FFT]            [7. /dsprms]
  │                             low  (LP 150Hz)                1024-pt Hann + realfft       (если dsp_rmspower)
  ▼                             mid  (BP 800Hz)                ├─► centroid_bins -> remap   dsp_gain(rms)
[Controller / Адаптив]          high (HP 3500Hz)               ├─► energy -> fms_smooth     
  corr_gain -> Lag              │                              │         -> sms_smooth      
  ├─► low/mid/high gain ────────┤                              └─► flux -> peak decay 3s -> flux_norm (0..1)
  ├─► kick_thresh  ─────────────┼──────────────────────┐                                         │
  ├─► snare_thresh ─────────────┼────────────────────┐ │                                         │
  └─► rythm_thresh (не юзается) │                    │ │                                         │
                                ▼                    ▼ ▼                                         ▼
                          brms[0..3]         [6. BeatDetectors]
                          (rms * pregain)    kick  <- brms[0], thr=kick_thresh
                          levels[0..3]       snare <- brms[2], thr=snare_thresh
                          -> /low /mid /high rythm <- flux_norm, thr=rd.threshold (ручной!)
                                             │
                                             ▼
                                      [CounterBank 4/8/16]
                                      kick.1  -> trigger4k/8k/16k + beat_phase = c4.phase()
                                      snare.1 -> trigger4s/8s/16s
```

---

## Базовые примитивы (`src/config.rs`, `src/dsp.rs`)

### `GainCfg` (аналог TD Math CHOP)
```rust
y = postoff + gain * (preoff + x)
// если задан torange = Some((lo, hi)), подразумевается fromrange 0..1 БЕЗ clamp:
out = lo + (hi - lo) * y
```
Всегда активен (bypass нет).

### `SigmoidCfg` (кусочно-логистическая кривая)
- Если `enabled == false` -> возвращает `x` линейно.
- Если `enabled == true`:
  ```
  k_eff = if !asymmetric { k } else if x < center { k_left } else { k_right }
  out = ceil / (1.0 + exp(-k_eff * (x - center)))
  ```
  Непрерывна в `x = center` (всегда `ceil / 2`), в асимметричном режиме может иметь излом производной в центре.

### `SmoothFilter` (аналог TD Filter CHOP)
Скользящее среднее (boxcar) по окну `width_s`:
- `target_len = (width_s / dt).round().max(1)` (при `width_s == 0` — 1 сэмпл, т.е. без сглаживания).
- Хранит `VecDeque<f32>` и инкрементальную `sum`. При изменении `width_s` или `dt` окно динамически подрезается/растёт.

### `Lag` (аналог TD Lag CHOP, `src/dsp.rs:156-173`)
Двухпеременное состояние `(y, v)` — позиция и скорость. Stateful, без bypass, не сбрасывается при смене параметров и даже при `restart_audio`:
```rust
rising = target > y
lag   = (if rising { lag_up } else { lag_dn }).max(1e-4)
accel = (if rising { accel_up } else { accel_dn }).max(1e-4)

desired_v = (target - y) / lag
max_dv    = accel * dt
v        += (desired_v - v).clamp(-max_dv, max_dv)
y        += v * dt
```
Дефолт: `lag_up = 2.0`, `lag_dn = 4.0`, `accel_up = 1.0`, `accel_dn = 3.0`.

---

## Шаги пайплайна (`src/engine.rs`)

### 1. Вычитка кольца
Из `ringbuf` (ёмкость `48000 * 2 = 96000` сэмплов) вычитывается всё накопленное, но **не более 8192 сэмплов** за тик (чтобы при подвисании не зависнуть на огромном блоке). `ring_fill = occupied_len / RING_CAP`.

### 2. Пре-компрессор (`apply_compressor`, `engine.rs:333-347`)
Выполняется по-сэмплово (без attack/release огибающей), если `cfg.compressor.enabled == true`:
```rust
thr      = 10^(threshold_db / 20)
makeup   = 10^(makeup_db / 20)
exponent = 1.0 / ratio.max(1e-3) - 1.0
if |s| > thr:
    comp = (|s| / thr)^exponent.clamp(1/64, 64)   // лимит ±36 дБ от inf/NaN
    s *= comp
s *= makeup
```
**Важная особенность**: в дефолте (`threshold_db = -20.6, ratio = 0.638, makeup_db = 6.9` из дампа TD `audiodyna`) `ratio < 1.0` -> `exponent > 0` -> это **экспандер**, он **раздувает** пики выше порога, а не жмёт их! При `ratio > 1` (как в `presets/hall.ron` = 1.4, `headphones.ron` = 1.5) — классическое сжатие.

### 3. Входной гейн (`apply_input_gain`)
`s = cfg.input_gain.apply(s)` для каждого сэмпла в `frame`. Дефолт: `preoff=0, gain=1, postoff=0` (прозрачен).
После него считается `input_rms = rms_power(&frame) = sqrt(mean(s^2))`.

### 4. Адаптивное управление (`src/control.rs`)
Вызывается на каждом тике **даже если `cfg.control.enabled == false`** (чтобы `Lag` оставался разогретым и GUI мог показывать графики/живые значения):
1. `level = if control_rms { input_rms } else { input_rms.abs() }` *(см. gotchas: `input_rms` уже ≥ 0)*.
2. `corr = corr_gain.apply(level)` (дефолт: `0.64 * (0.1 + x)`).
3. `l = lag.process(corr, &cfg.lag, dt)`.
4. Гейны полос из `l`:
   - `low_gain`: `preoff=0.2, gain=4.57, postoff=-0.2`
   - `mid_gain`: `preoff=0.5, gain=4.05, postoff=-0.6`
   - `high_gain`: `preoff=0.0, gain=1.93, postoff=0.0` (или `high_gain_alt`: `0.0, 0.77, 0.3` при `use_high_alt = true`)
5. Пороги детекторов из `l`:
   - `kick_x = kick_map.apply(l)` -> `kick_thresh = kick_sigmoid.eval(kick_x)`
   - `snare_x = snare_map.apply(l)` -> `snare_thresh = snare_sigmoid.eval(snare_x)`
   - `rythm_x = rythm_map.apply(l)` -> `rythm_thresh = rythm_sigmoid.eval(rythm_x)`

Когда `cfg.control.enabled == true`:
- `low_gain`, `mid_gain`, `high_gain` подменяют `band.gain` внутри `BandBank`.
- `kick_thresh`, `snare_thresh` подменяют `threshold` у детекторов `kick` (индекс 0) и `snare` (индекс 1).
- `rythm_thresh` в `engine.rs` **НЕ подменяет** порог `rythm` (индекс 2)!

### 5. Полосы (`BandBank` + `BandProcessor`, `src/dsp.rs`)
Три фиксированных процессора (индексы `0 = low`, `1 = mid`, `2 = high`).
- Фильтр: `BiquadCascade` из `N = (rolloff_db_oct / 6.0).round().clamp(1, 8)` одинаковых RBJ-биквадов (Direct Form I).
  - `low`: LowPass 150 Гц, rolloff 20 (3 биквада), Q=0.707, pregain 1.0
  - `mid`: BandPass 800 Гц (constant 0 dB peak gain), rolloff 20 (3 биквада), Q=0.707, pregain 2.0
  - `high`: HighPass 3500 Гц, rolloff 15 (3 биквада), Q=0.8, pregain 4.0
- `BandBank::process_frame` делает **один проход** по `mono`, прогоняя каждый сэмпл через все активные полосы и суммируя `f * f`.
- Далее `finish_tick(rms, eff_cfg, dt)`:
  - Если `!active`: `brms = 0.0`, в `smooth` подаётся `0.0`.
  - Если `active`:
    ```rust
    pre = rms * cfg.pregain                              // -> brms[i] (идёт в детекторы!)
    lvl = ((pre - cfg.threshold) * cfg.gain).clamp(0.0, 100.0)
    out = smooth.process(lvl + cfg.add, cfg.smooth_s, dt) // -> levels[i] (идёт в OSC /low /mid /high)
    ```
  - В дефолтном пресете `add` отрицательный (`-0.492`, `-0.363`, `-0.32`), поэтому в тишине `levels` уходят в минус (для QLC+ есть опция `osc.clip_levels_at_zero`). В `presets/hall.ron` и `headphones.ron` `add = 0.0`.

### 6. Спектр (`Spectrum`, `src/dsp.rs:243-311`)
- `FFT_SIZE = 1024`, реальный БПФ (`realfft`), окно Ханна.
- Если `frame` не пуст, сдвигаем внутреннее кольцо `ring[1024]` (`rotate_left` или берём последние 1024 сэмпла), умножаем на окно, считаем 513 комплексных бинов (`0..=512`).
- По магнитудам `m = c.norm()`:
  - `centroid_bins = (Σ i * m_i) / (Σ m_i)` — **в номерах бинов, не в Гц!** (при 48 кГц 1 бин ≈ 46.875 Гц, т.е. дефолтный `18..32` ≈ `844..1500` Гц).
  - `energy = Σ m_i` (сумма магнитуд).
  - `flux = (Σ max(m_i - prev_m_i, 0)) / 513`.
- В `engine.rs`:
  - `centroid = spectral.centroid(centroid_bins)` -> линейный ремап `centroid_lo..centroid_hi` -> `0..1` (clamp).
  - `fms_e = fms_smooth.process(energy, fms_smooth_s, dt)` (дефолт 0.5 с) -> ремап `fms_lo..fms_hi` -> `0..1` -> `/fmsd`.
  - `sms_e = sms_smooth.process(energy, sms_smooth_s, dt)` (дефолт 10.0 с) -> ремап `sms_lo..sms_hi` -> `0..1` -> `/smsd`.
  - `flux_norm`: автонормировка на затухающий пик с постоянной времени 3 сек:
    ```rust
    flux_peak = (flux_peak * exp(-dt / 3.0)).max(spectrum.flux).max(1e-6)
    flux_norm = (spectrum.flux / flux_peak).clamp(0.0, 1.0)
    ```

### 7. Детекторы ударов и счётчики (`src/detect.rs`)
Входы детекторов:
- `kick` (0): `brms[0]` (`low` RMS * pregain, **ДО** порога/гейна/add/сглаживания полосы!)
- `snare` (1): `brms[2]` (`high` RMS * pregain)
- `rythm` (2): `flux_norm` (0..1)

Логика `BeatDetector::process(value, cfg, dt) -> (gate, trigger)`:
1. Если `!cfg.active`: всё сбрасывается в `0.0` / `false`, возврат `(0, 0)`.
2. `cooldown_s -= dt` (если > 0).
3. Гистерезис: `on_thr = threshold`, `off_thr = if hysteresis_enabled { (threshold - hysteresis).max(0) } else { threshold }`.
   `gate = if prev_gate { value > off_thr } else { value > on_thr }`.
4. Фронт: `rising = gate && !prev_gate`. Если `rising && cooldown_s <= 0`: `impulse = 1.0`, `cooldown_s = retrigger_s`.
5. Trigger hold:
   - Если `trigger_hold_enabled && trigger_hold_s > 0`: держит `trigger_out = 1.0`, пока после последнего `impulse` не пройдёт `trigger_hold_s` без новых импульсов.
   - Иначе `trigger_out = impulse` (один compute-тик = `1.0`, потом `0.0`).

Огибающие для GUI-ламп (`engine.rs:214-217`):
- `env_decay = exp(-dt / 0.12)` (120 мс спад).
- `kick_env` и `rythm_env` берут `trigger` (`*.1`), а `snare_env` берёт `gate.max(trigger)` (`snare.0.max(snare.1)`).

Счётчики долей `CounterBank` (`c4`, `c8`, `c16`):
- Кормятся от `kick.1` и `snare.1` (инкремент строго по фронту `0 -> 1`, так что `trigger_hold` не ломает счёт).
- `count` циклически бежит `1..=modulo`; импульс `1.0` выдаётся на `count == 1` (начало цикла).
- `beat_phase = kick_counts.c4.phase()`: `0.0` если ударов ещё не было, иначе `(count - 1) / 4.0`, т.е. дискретные значения **`0.0, 0.25, 0.50, 0.75`**.

### 8. `/dsprms`
Отдельный необязательный канал (`cfg.dsp_rmspower`, по умолчанию `false`):
- `dsp_rms = cfg.dsp_gain.apply(rms_power(&frame))` (после компрессора и `input_gain`).
- Ни на полосы, ни на детекторы, ни на адаптив не влияет.
