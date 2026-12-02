//! Каузальный трекер темпа (BPM) и фазовый осциллятор (PLL) по мотивам BTrack (Stark & Davies).
//!
//! - Накапливает 5 секунд объединённой ритмической ODF (даунсэмпл до ~62.5 Гц).
//! - Раз в ~0.35 с прогоняет банк гребенчатых фильтров (70..180 BPM) с Rayleigh-приором
//!   вокруг 120 BPM (предотвращает октавные скачки 60 ↔ 240 BPM).
//! - Крутит гладкую фазу `phase ∈ [0.0, 1.0)` и мягко подтягивает её к пикам ударов через PLL,
//!   так что `/beatPhase` не замирает в ямах и не сбивается от одного пропущенного кика.

use std::collections::VecDeque;

const MIN_BPM: f32 = 70.0;
const MAX_BPM: f32 = 180.0;
const RAYLEIGH_CENTER_BPM: f32 = 120.0;
const DECIMATE_HOPS: usize = 3; // 187.5 Гц / 3 ≈ 62.5 Гц (шаг 16 мс)
const WINDOW_SECS: f32 = 5.0;

#[derive(Clone, Debug)]
pub struct BpmPllTracker {
    odf_ring: VecDeque<f32>,
    decim_acc: f32,
    decim_cnt: usize,
    eval_timer_s: f32,
    pub bpm: f32,
    pub confidence: f32,
    pub phase: f32,
}

impl Default for BpmPllTracker {
    fn default() -> Self {
        Self {
            odf_ring: VecDeque::with_capacity(384),
            decim_acc: 0.0,
            decim_cnt: 0,
            eval_timer_s: 0.0,
            bpm: 120.0,
            confidence: 0.0,
            phase: 0.0,
        }
    }
}

impl BpmPllTracker {
    pub fn reset(&mut self) {
        self.odf_ring.clear();
        self.decim_acc = 0.0;
        self.decim_cnt = 0;
        self.eval_timer_s = 0.0;
        self.bpm = 120.0;
        self.confidence = 0.0;
        self.phase = 0.0;
    }

    /// Обновить трекер на одном хопе `dt`.
    /// `combined_odf` — объединённая функция атак (`kick + rythm`), `beat_hit` — срабатывание `kick` (или `rythm`).
    pub fn step(&mut self, combined_odf: f32, beat_hit: bool, dt: f32, silenced: bool) {
        let dt = dt.max(1e-4);

        // 1. Свободно бегущий фазовый осциллятор (в паузах тоже держит ровный ход)
        self.phase = (self.phase + dt * self.bpm / 60.0).rem_euclid(1.0);

        if silenced {
            self.confidence *= (-dt / 4.0).exp();
            return;
        }

        // 2. Прореживаем ODF до ~62.5 Гц для быстрого расчёта comb filterbank
        self.decim_acc = self.decim_acc.max(combined_odf);
        self.decim_cnt += 1;
        if self.decim_cnt >= DECIMATE_HOPS {
            let decim_dt = dt * DECIMATE_HOPS as f32;
            let max_len = (WINDOW_SECS / decim_dt).round().clamp(64.0, 512.0) as usize;
            self.odf_ring.push_back(self.decim_acc);
            while self.odf_ring.len() > max_len {
                self.odf_ring.pop_front();
            }
            self.decim_acc = 0.0;
            self.decim_cnt = 0;
        }

        // 3. PLL подтяжка фазы к реальному удару бочки/ритма
        if beat_hit {
            // Знаковая фазовая ошибка в [-0.5, +0.5]: хотим, чтобы удар приходился в phase == 0.0
            let err = if self.phase > 0.5 {
                1.0 - self.phase
            } else {
                -self.phase
            };
            let kp = 0.22;
            let ki = 0.45;
            self.phase = (self.phase + kp * err).rem_euclid(1.0);
            self.bpm = (self.bpm + ki * err).clamp(MIN_BPM, MAX_BPM);
        }

        // 4. Периодическая переоценка темпа (каждые 0.35 с) гребенчатым фильтром + Rayleigh prior
        self.eval_timer_s += dt;
        if self.eval_timer_s >= 0.35 {
            self.eval_timer_s = 0.0;
            let decim_rate = 1.0 / (dt * DECIMATE_HOPS as f32);
            self.estimate_bpm(decim_rate);
        }
    }

    fn estimate_bpm(&mut self, odf_rate_hz: f32) {
        let n = self.odf_ring.len();
        if n < 96 {
            return;
        }
        let buf: Vec<f32> = self.odf_ring.iter().copied().collect();
        let mean = buf.iter().sum::<f32>() / n as f32;
        let centered: Vec<f32> = buf.iter().map(|&x| (x - mean).max(0.0)).collect();
        let energy: f32 = centered.iter().map(|&x| x * x).sum();
        if energy < 1e-6 {
            return;
        }

        let min_lag = ((60.0 / MAX_BPM) * odf_rate_hz).floor().max(4.0) as usize;
        let max_lag = ((60.0 / MIN_BPM) * odf_rate_hz).ceil().min((n / 2) as f32) as usize;
        if max_lag <= min_lag {
            return;
        }

        // Автокорреляция по лагам + гребенчатая сумма гармоник (lag, 2*lag, 3*lag) × Rayleigh prior
        let mut acf = vec![0.0f32; (max_lag * 3 + 2).min(n)];
        for (lag, slot) in acf.iter_mut().enumerate().skip(min_lag) {
            let mut sum = 0.0f32;
            for i in lag..n {
                sum += centered[i] * centered[i - lag];
            }
            *slot = sum / (n - lag) as f32;
        }

        let mut best_lag = min_lag;
        let mut best_score = -1.0f32;
        let mut sum_scores = 0.0f32;
        let mut count_scores = 0usize;

        for lag in min_lag..=max_lag {
            let bpm = 60.0 * odf_rate_hz / lag as f32;
            // Гребенчатый резонанс по 1x, 2x, 3x кратным периодам
            let mut comb = acf[lag];
            if lag * 2 < acf.len() {
                comb += 0.55 * acf[lag * 2];
            }
            if lag * 3 < acf.len() {
                comb += 0.30 * acf[lag * 3];
            }
            // Rayleigh-приор вокруг 120 BPM (гасит октавные скачки)
            let prior = rayleigh_bpm_prior(bpm);
            // Мягкая инерция в пользу текущего уверенного BPM
            let continuity = if self.confidence > 0.35 {
                let d = ((bpm - self.bpm) / 12.0).abs();
                1.0 + 0.18 * (-0.5 * d * d).exp()
            } else {
                1.0
            };
            let score = comb * prior * continuity;
            sum_scores += score;
            count_scores += 1;
            if score > best_score {
                best_score = score;
                best_lag = lag;
            }
        }

        let avg = (sum_scores / count_scores.max(1) as f32).max(1e-9);
        let peak_ratio = (best_score / avg).clamp(0.0, 8.0);
        let new_conf = ((peak_ratio - 1.15) / 2.2).clamp(0.0, 1.0);

        if new_conf > 0.15 {
            // Параболическая интерполяция пика вокруг best_lag для суб-биновой точности BPM
            let lag_refined = if best_lag > min_lag && best_lag < max_lag {
                let y0 = acf[best_lag - 1];
                let y1 = acf[best_lag];
                let y2 = acf[best_lag + 1];
                let denom = y0 - 2.0 * y1 + y2;
                let delta = if denom.abs() > 1e-9 {
                    (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5)
                } else {
                    0.0
                };
                best_lag as f32 + delta
            } else {
                best_lag as f32
            };
            let est_bpm = (60.0 * odf_rate_hz / lag_refined).clamp(MIN_BPM, MAX_BPM);
            let smooth = if self.confidence < 0.2 { 0.45 } else { 0.22 };
            self.bpm = (self.bpm * (1.0 - smooth) + est_bpm * smooth).clamp(MIN_BPM, MAX_BPM);
            self.confidence = self.confidence * 0.7 + new_conf * 0.3;
        }
    }
}

/// Rayleigh-подобное распределение предпочтения темпа с максимумом в `120 BPM`.
fn rayleigh_bpm_prior(bpm: f32) -> f32 {
    let x = (bpm / RAYLEIGH_CENTER_BPM).max(0.1);
    // f(x) = x * exp(0.5 * (1 - x^2)) -> максимум ровно 1.0 в x = 1.0 (120 BPM)
    (x * (0.5 * (1.0 - x * x)).exp()).clamp(0.15, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_onto_128_bpm_and_coasts_smoothly_through_breakdown() {
        let hop_dt = 256.0 / 48_000.0; // 5.333 мс
        let target_bpm = 128.0f32;
        let beat_period = 60.0 / target_bpm;
        let mut tr = BpmPllTracker::default();

        // 7 секунд ровного 128 BPM бита
        let steps = (7.0 / hop_dt) as usize;
        let mut next_beat = 0.2f32;
        for i in 0..steps {
            let t = i as f32 * hop_dt;
            let hit = t >= next_beat;
            if hit {
                next_beat += beat_period;
            }
            let odf = if hit { 1.0 } else { 0.02 };
            tr.step(odf, hit, hop_dt, false);
        }

        assert!(
            (tr.bpm - target_bpm).abs() < 3.0,
            "expected ~{target_bpm} BPM, got {:.2} (conf={:.2})",
            tr.bpm,
            tr.confidence
        );
        assert!(tr.confidence > 0.3);

        // 2 секунды ямы без ударов — фаза продолжает плавно вращаться, а BPM не улетает!
        let bpm_before = tr.bpm;
        let mut phase_advances = 0usize;
        let mut prev_p = tr.phase;
        for _ in 0..(2.0 / hop_dt) as usize {
            tr.step(0.01, false, hop_dt, false);
            if tr.phase != prev_p {
                phase_advances += 1;
            }
            prev_p = tr.phase;
        }
        assert!(phase_advances > 300);
        assert!((tr.bpm - bpm_before).abs() < 3.0);
    }
}
