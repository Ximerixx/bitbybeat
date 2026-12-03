//! Живой аудио-рантайм калибровки:
//! - `CalibPlayer`: воспроизведение через `cpal` (с выбором пары каналов, напр. 17/18 на XR18) или PulseAudio (`pacat`).
//! - `PulseCalibCapture` / `MultiChannelCapture`: прямой захват выбранного Pulse-источника (`parec`),
//!   многоканального `cpal`-устройства (`Auto-Channel Finder` для 18-канального XR18 + проверка фазы L/R)
//!   или текущего потока движка (`shared.calib_tap`).
//! - `LiveCalibHandle`: фоновый поток-оркестратор (ожидание чирпа -> запись -> оптимизация -> отчёт).

use super::chirp::{detect_preamble, generate_up_chirp, matched_filter_envelope, PreambleStyle};
use super::manifest::{CalibManifest, CalibTrackEntry, CALIB_SAMPLE_RATE};
use super::optimizer::{calibrate_from_recording, CalibMode, CalibResult};
use super::synth::load_or_generate_track_audio;
use super::wav_io::resample_linear;
use crate::config::Config;
use crate::shared::Shared;
use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct OutputDeviceInfo {
    pub name: String,
    pub channels: u16,
}

/// Чем слушать калибровочный трек на входе.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CalibInputChoice {
    /// Слушать текущий активный вход основной программы (`engine`).
    CurrentEngine,
    /// Прямой захват конкретного источника PulseAudio/PipeWire через `parec` (напр. микрофон ноутбука).
    PulseSource(String),
    /// Прямой захват конкретного `cpal`-устройства (вкл. 18-канальный XR18 с автопоиском каналов).
    CpalDevice(String),
}

/// Куда воспроизводить калибровочный трек при запуске из `bitbybeat`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CalibOutputChoice {
    /// Устройство вывода `cpal` по умолчанию.
    CpalDefault,
    /// Выход PulseAudio/PipeWire (sink) через `pacat` (человекочитаемые имена на Linux).
    PulseSink(String),
    /// Конкретное устройство вывода `cpal` (поддерживает выбор пары каналов, напр. `17–18` на XR18).
    CpalDevice(String),
}

fn dev_name(d: &cpal::Device) -> String {
    d.description()
        .map(|desc| desc.name().to_string())
        .unwrap_or_else(|_| "?".into())
}

/// Список доступных устройств вывода `cpal` (включая многоканальные интерфейсы вроде XR18 18ch).
pub fn list_output_devices() -> Vec<OutputDeviceInfo> {
    let host = cpal::default_host();
    let mut out = Vec::new();
    if let Ok(devs) = host.output_devices() {
        for d in devs {
            let channels = d.default_output_config().map(|c| c.channels()).unwrap_or(0);
            out.push(OutputDeviceInfo {
                name: dev_name(&d),
                channels,
            });
        }
    }
    out
}

/// Неблокирующий плеер калибровочного сигнала в выбранную пару выходных каналов `cpal`.
pub struct AudioPlayer {
    _stream: cpal::Stream,
    stop: Arc<AtomicBool>,
}

impl AudioPlayer {
    pub fn start(
        device_name: Option<&str>,
        out_pair: [usize; 2],
        mono_48k: &[f32],
    ) -> Result<Self> {
        let host = cpal::default_host();
        let device = match device_name {
            None => host
                .default_output_device()
                .ok_or_else(|| anyhow!("нет устройства вывода по умолчанию"))?,
            Some(name) => host
                .output_devices()?
                .find(|d| dev_name(d) == name)
                .ok_or_else(|| anyhow!("устройство вывода не найдено: {name}"))?,
        };
        let supported = device.default_output_config()?;
        let dev_sr = supported.sample_rate();
        let ch = supported.channels() as usize;
        if ch == 0 {
            return Err(anyhow!("устройство вывода сообщило 0 каналов"));
        }
        let fmt = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();

        let samples = Arc::new(resample_linear(mono_48k, CALIB_SAMPLE_RATE, dev_sr));
        let pos = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let c0 = out_pair[0].min(ch - 1);
        let c1 = out_pair[1].min(ch - 1);

        let err_fn = |e: cpal::Error| {
            crate::diag::warn("calib", format!("ошибка вывода cpal: {e}"));
        };

        macro_rules! build_out {
            ($T:ty, $conv:expr) => {{
                let samples_c = Arc::clone(&samples);
                let pos_c = Arc::clone(&pos);
                let stop_c = Arc::clone(&stop);
                let conv = $conv;
                device.build_output_stream(
                    config,
                    move |data: &mut [$T], _| {
                        let stopped = stop_c.load(Ordering::Relaxed);
                        let mut cur = pos_c.load(Ordering::Relaxed);
                        for frame in data.chunks_mut(ch) {
                            let v = if !stopped && cur < samples_c.len() {
                                let s = samples_c[cur];
                                cur += 1;
                                s
                            } else {
                                0.0
                            };
                            for slot in frame.iter_mut() {
                                *slot = conv(0.0);
                            }
                            frame[c0] = conv(v);
                            frame[c1] = conv(v);
                        }
                        pos_c.store(cur, Ordering::Relaxed);
                    },
                    err_fn,
                    None,
                )?
            }};
        }

        let stream = match fmt {
            cpal::SampleFormat::F32 => build_out!(f32, |s: f32| s),
            cpal::SampleFormat::F64 => build_out!(f64, |s: f32| s as f64),
            cpal::SampleFormat::I16 => {
                build_out!(i16, |s: f32| (s.clamp(-1.0, 1.0) * 32767.0) as i16)
            }
            cpal::SampleFormat::I32 => {
                build_out!(i32, |s: f32| (s.clamp(-1.0, 1.0) as f64 * 2_147_483_647.0) as i32)
            }
            cpal::SampleFormat::U16 => build_out!(u16, |s: f32| {
                (((s.clamp(-1.0, 1.0) + 1.0) * 0.5) * u16::MAX as f32) as u16
            }),
            other => return Err(anyhow!("неподдерживаемый формат вывода: {other:?}")),
        };

        stream.play()?;
        Ok(Self {
            _stream: stream,
            stop,
        })
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Воспроизведение калибровочного буфера в конкретный PulseAudio/PipeWire sink через `pacat`.
struct PulsePlayer {
    child: Mutex<Child>,
    stop: Arc<AtomicBool>,
    feeder: Option<JoinHandle<()>>,
}

impl PulsePlayer {
    fn start(sink: &str, mono_48k: &[f32]) -> Result<Self> {
        let mut child = Command::new("pacat")
            .args([
                "--playback",
                "-d",
                sink,
                "--format=float32le",
                "--channels=2",
                &format!("--rate={CALIB_SAMPLE_RATE}"),
                "--latency-msec=20",
                "-n",
                "bitbybeat-calib",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| anyhow!("не удалось запустить pacat для вывода PulseAudio: {e}"))?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("нет stdin у pacat"))?;

        let samples = mono_48k.to_vec();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);

        let feeder = std::thread::spawn(move || {
            // Скармливаем стерео f32le кусками по 1024 фрейма (8 КБ), чтобы быстро реагировать на stop.
            let mut chunk_bytes = Vec::with_capacity(1024 * 8);
            for chunk in samples.chunks(1024) {
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                chunk_bytes.clear();
                for &s in chunk {
                    let b = s.to_le_bytes();
                    chunk_bytes.extend_from_slice(&b);
                    chunk_bytes.extend_from_slice(&b);
                }
                if stdin.write_all(&chunk_bytes).is_err() {
                    break;
                }
            }
            let _ = stdin.flush();
        });

        Ok(Self {
            child: Mutex::new(child),
            stop,
            feeder: Some(feeder),
        })
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut ch) = self.child.lock() {
            let _ = ch.kill();
        }
    }
}

impl Drop for PulsePlayer {
    fn drop(&mut self) {
        self.stop();
        if let Ok(mut ch) = self.child.lock() {
            let _ = ch.wait();
        }
        if let Some(h) = self.feeder.take() {
            let _ = h.join();
        }
    }
}

enum CalibPlayer {
    Cpal(AudioPlayer),
    Pulse(PulsePlayer),
}

impl CalibPlayer {
    fn start(choice: &CalibOutputChoice, out_pair: [usize; 2], mono_48k: &[f32]) -> Result<Self> {
        match choice {
            CalibOutputChoice::CpalDefault => {
                Ok(Self::Cpal(AudioPlayer::start(None, out_pair, mono_48k)?))
            }
            CalibOutputChoice::CpalDevice(name) => Ok(Self::Cpal(AudioPlayer::start(
                Some(name.as_str()),
                out_pair,
                mono_48k,
            )?)),
            CalibOutputChoice::PulseSink(sink) => {
                Ok(Self::Pulse(PulsePlayer::start(sink, mono_48k)?))
            }
        }
    }

    fn stop(&self) {
        match self {
            Self::Cpal(p) => p.stop(),
            Self::Pulse(p) => p.stop(),
        }
    }
}

/// Прямой захват PulseAudio/PipeWire источника через `parec` исключительно для калибровки
/// (не трогает активный аудиовход основного движка!).
struct PulseCalibCapture {
    child: Child,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    buf: Arc<Mutex<Vec<f32>>>,
}

impl PulseCalibCapture {
    fn open(source: &str) -> Result<Self> {
        let mut child = Command::new("parec")
            .args([
                "-d",
                source,
                "--format=float32le",
                "--channels=1",
                &format!("--rate={CALIB_SAMPLE_RATE}"),
                "--latency-msec=10",
                "-n",
                "bitbybeat-calib-in",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| anyhow!("не удалось запустить parec для входа '{source}': {e}"))?;

        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("нет stdout у parec"))?;

        let buf = Arc::new(Mutex::new(Vec::with_capacity(CALIB_SAMPLE_RATE as usize * 20)));
        let buf2 = Arc::clone(&buf);
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);

        let handle = std::thread::spawn(move || {
            let mut raw = [0u8; 8192];
            let mut carry: Vec<u8> = Vec::with_capacity(4);
            const MAX_CAP: usize = CALIB_SAMPLE_RATE as usize * 120;
            while !stop2.load(Ordering::Relaxed) {
                match stdout.read(&mut raw) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        carry.extend_from_slice(&raw[..n]);
                        let full = carry.len() / 4 * 4;
                        if let Ok(mut g) = buf2.lock() {
                            let mut i = 0;
                            while i < full && g.len() < MAX_CAP {
                                g.push(f32::from_le_bytes([
                                    carry[i],
                                    carry[i + 1],
                                    carry[i + 2],
                                    carry[i + 3],
                                ]));
                                i += 4;
                            }
                        }
                        carry.drain(..full);
                    }
                }
            }
        });

        Ok(Self {
            child,
            stop,
            handle: Some(handle),
            buf,
        })
    }

    fn snapshot(&self) -> Vec<f32> {
        self.buf.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl Drop for PulseCalibCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Результат многоканального сканирования (`Auto-Channel Finder` для XR18 и USB-микшеров).
#[derive(Clone, Debug)]
pub struct MultiChannelScan {
    /// Выбранные 0-based индексы активных каналов (напр. `[16, 17]` для XR18 Main L/R).
    pub picked_channels: Vec<usize>,
    /// Фазовая корреляция пары каналов (`+1` = в фазе, `-1` = противофаза!).
    pub stereo_phase_corr: Option<f32>,
    /// Сверенный чистый моно-сигнал (если противофаза — берётся только первый канал, чтобы не убить бас!).
    pub mono_48k: Vec<f32>,
    /// Предупреждение о противофазе или проблеме каналов (если есть).
    pub warning: Option<String>,
}

/// Проанализировать многоканальную запись (`channels[c][sample]`) и автоматически выбрать рабочие каналы.
pub fn pick_best_channels(channels: &[Vec<f32>], sr: u32) -> MultiChannelScan {
    let n_ch = channels.len();
    if n_ch == 0 {
        return MultiChannelScan {
            picked_channels: Vec::new(),
            stereo_phase_corr: None,
            mono_48k: Vec::new(),
            warning: None,
        };
    }
    if n_ch == 1 {
        return MultiChannelScan {
            picked_channels: vec![0],
            stereo_phase_corr: None,
            mono_48k: resample_linear(&channels[0], sr, CALIB_SAMPLE_RATE),
            warning: None,
        };
    }

    let tpl = generate_up_chirp(sr, 1.0);
    let scan_len = (sr as usize * 12).min(channels[0].len());
    let mut scores: Vec<(usize, f32, f32)> = Vec::with_capacity(n_ch);
    for (c, buf) in channels.iter().enumerate() {
        let len = scan_len.min(buf.len());
        let env = matched_filter_envelope(&buf[..len], &tpl);
        let max_corr = env.iter().copied().fold(0.0f32, f32::max);
        let rms = crate::dsp::rms_power(&buf[..len]);
        scores.push((c, max_corr, rms));
    }
    scores.sort_by(|a, b| b.1.total_cmp(&a.1));

    let best = scores[0];
    let mut picked = vec![best.0];
    let mut phase_corr = None;
    let mut warning = None;

    if scores.len() >= 2 && best.1 > 1e-4 && scores[1].1 >= best.1 * 0.55 {
        let second = scores[1].0;
        let a = &channels[best.0];
        let b = &channels[second];
        let n = a.len().min(b.len());
        let mut dot = 0.0f64;
        let mut ea = 0.0f64;
        let mut eb = 0.0f64;
        for i in 0..n {
            let va = a[i] as f64;
            let vb = b[i] as f64;
            dot += va * vb;
            ea += va * va;
            eb += vb * vb;
        }
        let corr = (dot / (ea.sqrt() * eb.sqrt()).max(1e-12)) as f32;
        phase_corr = Some(corr);

        if corr < -0.30 {
            warning = Some(format!(
                "Каналы {} и {} в противофазе (corr = {:.2}) — выбран только канал {}, чтобы при сведении в моно не пропадал бас!",
                best.0 + 1,
                second + 1,
                corr,
                best.0 + 1
            ));
        } else {
            picked.push(second);
            picked.sort();
        }
    }

    let n_samples = picked
        .iter()
        .map(|&c| channels[c].len())
        .min()
        .unwrap_or(0);
    let mut mono = vec![0.0f32; n_samples];
    let inv = 1.0 / picked.len().max(1) as f32;
    for &c in &picked {
        for (dst, &s) in mono.iter_mut().zip(&channels[c][..n_samples]) {
            *dst += s * inv;
        }
    }

    MultiChannelScan {
        picked_channels: picked,
        stereo_phase_corr: phase_corr,
        mono_48k: resample_linear(&mono, sr, CALIB_SAMPLE_RATE),
        warning,
    }
}

/// Прямой многоканальный захват `cpal` (для XR18 `Auto-Channel Finder` или прямого cpal-входа).
struct MultiChannelCapture {
    _stream: cpal::Stream,
    bufs: Arc<Mutex<Vec<Vec<f32>>>>,
    pub sample_rate: u32,
    pub channels: usize,
    pub device_name: String,
}

impl MultiChannelCapture {
    fn open(device_name: Option<&str>) -> Result<Self> {
        let host = cpal::default_host();
        let device = match device_name {
            None => host
                .default_input_device()
                .ok_or_else(|| anyhow!("нет входного устройства cpal"))?,
            Some(name) => host
                .input_devices()?
                .find(|d| dev_name(d) == name)
                .ok_or_else(|| anyhow!("входное устройство cpal не найдено: {name}"))?,
        };
        let actual_name = dev_name(&device);
        let supported = device.default_input_config()?;
        let sr = supported.sample_rate();
        let ch = (supported.channels() as usize).clamp(1, 32);
        let fmt = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();

        let bufs: Arc<Mutex<Vec<Vec<f32>>>> = Arc::new(Mutex::new(
            (0..ch).map(|_| Vec::with_capacity(sr as usize * 16)).collect(),
        ));
        let err_fn = |e: cpal::Error| {
            crate::diag::warn("calib", format!("ошибка многоканального захвата: {e}"));
        };

        macro_rules! build_in {
            ($T:ty, $conv:expr) => {{
                let bufs_c = Arc::clone(&bufs);
                let conv = $conv;
                device.build_input_stream(
                    config,
                    move |data: &[$T], _| {
                        if let Ok(mut guard) = bufs_c.try_lock() {
                            for frame in data.chunks(ch) {
                                for (c, &raw) in frame.iter().enumerate() {
                                    if c < guard.len() {
                                        guard[c].push(conv(raw));
                                    }
                                }
                            }
                        }
                    },
                    err_fn,
                    None,
                )?
            }};
        }

        let stream = match fmt {
            cpal::SampleFormat::F32 => build_in!(f32, |s: f32| s),
            cpal::SampleFormat::F64 => build_in!(f64, |s: f64| s as f32),
            cpal::SampleFormat::I16 => build_in!(i16, |s: i16| s as f32 / 32768.0),
            cpal::SampleFormat::I32 => build_in!(i32, |s: i32| (s as f64 / 2_147_483_648.0) as f32),
            cpal::SampleFormat::U16 => {
                build_in!(u16, |s: u16| (s as f32 / u16::MAX as f32) * 2.0 - 1.0)
            }
            other => return Err(anyhow!("неподдерживаемый формат cpal: {other:?}")),
        };
        stream.play()?;
        Ok(Self {
            _stream: stream,
            bufs,
            sample_rate: sr,
            channels: ch,
            device_name: actual_name,
        })
    }

    fn snapshot(&self) -> Vec<Vec<f32>> {
        self.bufs.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

/// Статус живой сессии калибровки для отображения в GUI.
#[derive(Clone, Debug)]
pub enum LiveCalibStatus {
    Idle,
    ListeningForChirp {
        elapsed_s: f32,
        input_peak: f32,
        playing_internal: bool,
    },
    Recording {
        track_title: String,
        progress: f32,
        input_peak: f32,
    },
    Optimizing {
        track_title: String,
    },
    Done(Box<CalibResult>),
    Failed(String),
}

/// Параметры запуска живой сессии калибровки из GUI.
#[derive(Clone, Debug)]
pub struct LiveCalibRequest {
    pub mode: CalibMode,
    pub input_choice: CalibInputChoice,
    pub play_internally: bool,
    pub output_choice: CalibOutputChoice,
    pub output_pair: [usize; 2],
    pub preamble_style: PreambleStyle,
    pub selected_track: Option<CalibTrackEntry>,
    pub auto_channel_scan: bool,
    /// Если true — записать выбранный вход калибровки также в `calibrated_config.input`.
    pub apply_input_to_config: bool,
    pub tracks_dir: PathBuf,
    pub base_config: Config,
}

/// Управляющий хэндл живой сессии калибровки (живёт в `gui::App`).
pub struct LiveCalibHandle {
    status: Arc<Mutex<LiveCalibStatus>>,
    cancel: Arc<AtomicBool>,
    _thread: Option<std::thread::JoinHandle<()>>,
}

impl LiveCalibHandle {
    pub fn start(shared: Arc<Shared>, req: LiveCalibRequest) -> Self {
        let status = Arc::new(Mutex::new(LiveCalibStatus::ListeningForChirp {
            elapsed_s: 0.0,
            input_peak: 0.0,
            playing_internal: req.play_internally,
        }));
        let cancel = Arc::new(AtomicBool::new(false));
        let st = Arc::clone(&status);
        let cx = Arc::clone(&cancel);

        let handle = std::thread::spawn(move || {
            let guarded = std::panic::AssertUnwindSafe(|| {
                run_live_calibration(shared, req, Arc::clone(&st), cx)
            });
            match std::panic::catch_unwind(guarded) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    if let Ok(mut g) = st.lock() {
                        *g = LiveCalibStatus::Failed(e.to_string());
                    }
                }
                Err(payload) => {
                    let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                        (*s).to_string()
                    } else if let Some(s) = payload.downcast_ref::<String>() {
                        s.clone()
                    } else {
                        "внутренняя ошибка потока калибровки".into()
                    };
                    crate::diag::error("calib", format!("паника калибратора: {msg}"));
                    if let Ok(mut g) = st.lock() {
                        *g = LiveCalibStatus::Failed(format!("внутренняя ошибка: {msg}"));
                    }
                }
            }
        });

        Self {
            status,
            cancel,
            _thread: Some(handle),
        }
    }

    pub fn status(&self) -> LiveCalibStatus {
        self.status
            .lock()
            .map(|g| g.clone())
            .unwrap_or(LiveCalibStatus::Idle)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for LiveCalibHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn set_status(slot: &Mutex<LiveCalibStatus>, val: LiveCalibStatus) {
    if let Ok(mut g) = slot.lock() {
        *g = val;
    }
}

enum CaptureSource {
    EngineTap,
    Pulse(PulseCalibCapture),
    CpalMulti(MultiChannelCapture),
}

fn run_live_calibration(
    shared: Arc<Shared>,
    req: LiveCalibRequest,
    status: Arc<Mutex<LiveCalibStatus>>,
    cancel: Arc<AtomicBool>,
) -> Result<()> {
    // 1. Открываем выбранный вход калибровки
    let (mut capture, input_used_label): (CaptureSource, String) = match &req.input_choice {
        CalibInputChoice::PulseSource(src) => {
            let cap = PulseCalibCapture::open(src)?;
            (CaptureSource::Pulse(cap), format!("pulse:{src}"))
        }
        CalibInputChoice::CpalDevice(dev) => {
            let cap = MultiChannelCapture::open(Some(dev.as_str()))?;
            let label = format!("cpal:{} [{}ch]", cap.device_name, cap.channels);
            (CaptureSource::CpalMulti(cap), label)
        }
        CalibInputChoice::CurrentEngine => {
            let mut m = crate::shared::Metrics::default();
            shared.metrics.copy_latest(&mut m);
            let is_non_cpal_or_special = req.base_config.input.source == crate::config::Source::File
                || req.base_config.input.pulse_source.is_some()
                || m.device_name.starts_with("pulse:")
                || m.device_name.starts_with("pw:")
                || m.device_name.starts_with("jack:")
                || m.device_name.starts_with("asio:")
                || m.device_name.starts_with("loopback:")
                || m.device_name.starts_with("file:");
            let use_multi = req.auto_channel_scan
                && req.mode == CalibMode::MixerLine
                && !is_non_cpal_or_special;
            if use_multi {
                match MultiChannelCapture::open(req.base_config.input.device.as_deref()) {
                    Ok(cap) if cap.channels > 1 => {
                        let label = format!("cpal:{} [{}ch]", cap.device_name, cap.channels);
                        (CaptureSource::CpalMulti(cap), label)
                    }
                    Ok(_) => {
                        shared.calib_tap.start();
                        (CaptureSource::EngineTap, m.device_name)
                    }
                    Err(e) => {
                        crate::diag::warn(
                            "calib",
                            format!("многоканальный сканер не открылся ({e}), слушаю основной вход"),
                        );
                        shared.calib_tap.start();
                        (CaptureSource::EngineTap, m.device_name)
                    }
                }
            } else {
                shared.calib_tap.start();
                (CaptureSource::EngineTap, m.device_name)
            }
        }
    };

    // Небольшая пауза 150 мс, чтобы вход стабилизировался до старта плеера
    std::thread::sleep(Duration::from_millis(150));

    // 2. Если режим «Играть отсюда» — поднимаем плеер (PulseAudio pacat или cpal)
    let mut _player: Option<CalibPlayer> = None;
    let play_start_instant: Option<Instant> = if req.play_internally {
        let entry = req
            .selected_track
            .as_ref()
            .ok_or_else(|| anyhow!("не выбран трек для воспроизведения"))?;
        let audio = load_or_generate_track_audio(entry, req.preamble_style)?;
        let p = CalibPlayer::start(&req.output_choice, req.output_pair, &audio)?;
        _player = Some(p);
        Some(Instant::now())
    } else {
        None
    };

    let t_listen_start = Instant::now();
    let max_wait_s = if req.play_internally { 12.0 } else { 90.0 };

    // 3. Фаза ожидания стартового чирпа
    let mut locked_manifest: Option<CalibManifest> = None;
    let mut locked_start_48k: usize = 0;
    let mut measured_latency_ms: Option<f32> = None;

    while !cancel.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(220));
        let elapsed = t_listen_start.elapsed().as_secs_f32();
        if elapsed > max_wait_s {
            shared.calib_tap.stop();
            return Err(anyhow!(
                "время ожидания стартового чирпа истекло ({max_wait_s:.0} с). Проверь выбранный вход ({input_used_label}) и громкость."
            ));
        }

        let (mono_48k, peak) = match &capture {
            CaptureSource::CpalMulti(mc) => {
                let snap = mc.snapshot();
                let scan = pick_best_channels(&snap, mc.sample_rate);
                let pk = scan
                    .mono_48k
                    .iter()
                    .rev()
                    .take(2400)
                    .map(|v| v.abs())
                    .fold(0.0f32, f32::max);
                (scan.mono_48k, pk)
            }
            CaptureSource::Pulse(pc) => {
                let raw = pc.snapshot();
                let pk = raw
                    .iter()
                    .rev()
                    .take(2400)
                    .map(|v| v.abs())
                    .fold(0.0f32, f32::max);
                (raw, pk)
            }
            CaptureSource::EngineTap => {
                let (raw, sr) = shared.calib_tap.snapshot();
                let pk = raw
                    .iter()
                    .rev()
                    .take(2400)
                    .map(|v| v.abs())
                    .fold(0.0f32, f32::max);
                (
                    resample_linear(&raw, sr.round().max(8000.0) as u32, CALIB_SAMPLE_RATE),
                    pk,
                )
            }
        };

        set_status(
            &status,
            LiveCalibStatus::ListeningForChirp {
                elapsed_s: elapsed,
                input_peak: peak,
                playing_internal: req.play_internally,
            },
        );

        if mono_48k.len() < CALIB_SAMPLE_RATE as usize {
            continue;
        }
        if let Some(lock) = detect_preamble(&mono_48k, CALIB_SAMPLE_RATE) {
            let found_m = if lock.crc_ok {
                super::manifest::find_track_by_id(&req.tracks_dir, lock.track_id)
                    .map(|e| e.manifest)
            } else {
                None
            }
            .or_else(|| {
                if req.play_internally {
                    req.selected_track.as_ref().map(|e| e.manifest.clone())
                } else {
                    None
                }
            });

            if let Some(m) = found_m {
                locked_start_48k = lock.start_sample;
                if let Some(t_play) = play_start_instant {
                    let buf_dur = mono_48k.len() as f32 / CALIB_SAMPLE_RATE as f32;
                    let chirp_t = lock.start_sample as f32 / CALIB_SAMPLE_RATE as f32;
                    let since_play = t_play.elapsed().as_secs_f32();
                    let est = ((since_play - (buf_dur - chirp_t)) * 1000.0).clamp(1.0, 500.0);
                    measured_latency_ms = Some(est);
                }
                locked_manifest = Some(m);
                break;
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        shared.calib_tap.stop();
        set_status(&status, LiveCalibStatus::Idle);
        return Ok(());
    }

    let manifest = locked_manifest.ok_or_else(|| anyhow!("манифест трека не найден"))?;
    let need_samples = locked_start_48k
        + ((manifest.total_duration_s() + 0.65) * CALIB_SAMPLE_RATE as f32).round() as usize;

    // 4. Фаза записи тела трека и хвостового чирпа
    while !cancel.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(120));
        let (cur_len, peak) = match &capture {
            CaptureSource::CpalMulti(mc) => {
                let snap = mc.snapshot();
                let n = snap.first().map(|v| v.len()).unwrap_or(0);
                let cur_48k =
                    (n as f64 * CALIB_SAMPLE_RATE as f64 / mc.sample_rate as f64) as usize;
                let pk = snap
                    .iter()
                    .map(|ch| {
                        ch.iter()
                            .rev()
                            .take(1024)
                            .map(|v| v.abs())
                            .fold(0.0f32, f32::max)
                    })
                    .fold(0.0f32, f32::max);
                (cur_48k, pk)
            }
            CaptureSource::Pulse(pc) => {
                let raw = pc.snapshot();
                let pk = raw
                    .iter()
                    .rev()
                    .take(1024)
                    .map(|v| v.abs())
                    .fold(0.0f32, f32::max);
                (raw.len(), pk)
            }
            CaptureSource::EngineTap => {
                let (raw, sr) = shared.calib_tap.snapshot();
                let cur_48k =
                    (raw.len() as f64 * CALIB_SAMPLE_RATE as f64 / sr.max(8000.0) as f64) as usize;
                let pk = raw
                    .iter()
                    .rev()
                    .take(1024)
                    .map(|v| v.abs())
                    .fold(0.0f32, f32::max);
                (cur_48k, pk)
            }
        };

        let progress = ((cur_len.saturating_sub(locked_start_48k)) as f32
            / (need_samples.saturating_sub(locked_start_48k)).max(1) as f32)
            .clamp(0.0, 1.0);
        set_status(
            &status,
            LiveCalibStatus::Recording {
                track_title: manifest.title.clone(),
                progress,
                input_peak: peak,
            },
        );
        if cur_len >= need_samples {
            break;
        }
    }

    if let Some(ref p) = _player {
        p.stop();
    }
    if cancel.load(Ordering::Relaxed) {
        shared.calib_tap.stop();
        set_status(&status, LiveCalibStatus::Idle);
        return Ok(());
    }

    // 5. Финальный снимок записи и оптимизация
    set_status(
        &status,
        LiveCalibStatus::Optimizing {
            track_title: manifest.title.clone(),
        },
    );

    let (captured_48k, detected_channels, phase_corr, ch_warning) = match &mut capture {
        CaptureSource::CpalMulti(mc) => {
            let snap = mc.snapshot();
            let scan = pick_best_channels(&snap, mc.sample_rate);
            (
                scan.mono_48k,
                scan.picked_channels,
                scan.stereo_phase_corr,
                scan.warning,
            )
        }
        CaptureSource::Pulse(pc) => (pc.snapshot(), Vec::new(), None, None),
        CaptureSource::EngineTap => {
            let (raw, sr) = shared.calib_tap.stop_and_take();
            (
                resample_linear(&raw, sr.round().max(8000.0) as u32, CALIB_SAMPLE_RATE),
                Vec::new(),
                None,
                None,
            )
        }
    };
    drop(capture);

    let mut result = calibrate_from_recording(
        &captured_48k,
        CALIB_SAMPLE_RATE,
        &req.base_config,
        req.mode,
        Some(&manifest),
        &req.tracks_dir,
    )?;

    result.diagnostics.input_used = input_used_label.clone();
    result.diagnostics.roundtrip_latency_ms = measured_latency_ms;

    // Предупреждаем явно, если в акустическом режиме сняли цифровой .monitor вместо микрофона
    if req.mode == CalibMode::AcousticMic && crate::audio::is_monitor(&input_used_label) {
        result.diagnostics.warnings.insert(
            0,
            format!(
                "Внимание: запись снята с программного монитора ({input_used_label}), а не с физического микрофона — АЧХ отражает цифровой loopback, а не зал!"
            ),
        );
    }

    if !detected_channels.is_empty() {
        result.diagnostics.detected_channels = detected_channels.clone();
        result.diagnostics.stereo_phase_corr = phase_corr;
        result.calibrated_config.input.channels_pick = detected_channels.clone();
        let ch_names: Vec<String> = detected_channels
            .iter()
            .map(|c| (c + 1).to_string())
            .collect();
        result.summary_notes.insert(
            0,
            format!(
                "Auto-Channel Finder: выбраны каналы [{}] (в config.input.channels_pick)",
                ch_names.join(", ")
            ),
        );
    }
    if let Some(w) = ch_warning {
        result.diagnostics.warnings.insert(0, w);
    }

    // Если пользователь выбрал отдельный вход калибровки и хочет переключить на него основную программу:
    if req.apply_input_to_config {
        match &req.input_choice {
            CalibInputChoice::PulseSource(src) => {
                result.calibrated_config.input.pulse_source = Some(src.clone());
                result.calibrated_config.input.device = None;
                result.calibrated_config.input.prefer_monitor = crate::audio::is_monitor(src);
            }
            CalibInputChoice::CpalDevice(dev) => {
                result.calibrated_config.input.pulse_source = None;
                result.calibrated_config.input.device = Some(dev.clone());
                result.calibrated_config.input.prefer_monitor = false;
            }
            CalibInputChoice::CurrentEngine => {}
        }
    }

    set_status(&status, LiveCalibStatus::Done(Box::new(result)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calib::chirp::{generate_preamble, PreambleStyle};

    #[test]
    fn auto_channel_finder_picks_xr18_channels_17_18_and_detects_phase_inversion() {
        let sr = CALIB_SAMPLE_RATE;
        let pre = generate_preamble(0x0001, PreambleStyle::FullTech);
        let n = pre.len();
        let mut chs: Vec<Vec<f32>> = (0..18).map(|_| vec![0.001f32; n]).collect();
        chs[16].copy_from_slice(&pre);
        chs[17].copy_from_slice(&pre);

        let scan = pick_best_channels(&chs, sr);
        assert_eq!(scan.picked_channels, vec![16, 17]);
        assert!(scan.stereo_phase_corr.unwrap_or(0.0) > 0.95);
        assert!(scan.warning.is_none());

        for s in &mut chs[17] {
            *s = -*s;
        }
        let inv_scan = pick_best_channels(&chs, sr);
        assert_eq!(inv_scan.picked_channels.len(), 1);
        assert!(inv_scan.stereo_phase_corr.unwrap_or(0.0) < -0.95);
        assert!(inv_scan.warning.is_some());
    }
}
