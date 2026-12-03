//! Аудиовход через cpal (md_plans/10 R6). Приоритет — устройства, включая monitor-источники
//! (loopback системного выхода). Сэмплы даунмиксятся в моно и пушатся в lock-free кольцо.

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ringbuf::traits::Producer;
use ringbuf::HeapProd;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

/// Частота, которую запрашиваем у parec (PulseAudio ресемплит источник под неё).
pub const PULSE_RATE: u32 = 48000;

/// Свести кадр в моно по выбранным каналам (пусто = среднее всех).
#[inline]
#[cfg(test)]
fn mono_pick(frame: &[f32], picks: &[usize]) -> f32 {
    mono_pick_map(frame, picks, |s| s)
}

/// Свести кадр в моно с конверсией сэмпла в f32.
#[inline]
fn mono_pick_map<T: Copy>(frame: &[T], picks: &[usize], to_f32: impl Fn(T) -> f32) -> f32 {
    if picks.is_empty() {
        frame.iter().map(|&s| to_f32(s)).sum::<f32>() / frame.len().max(1) as f32
    } else {
        let mut sum = 0.0;
        let mut n = 0;
        for &i in picks {
            if let Some(&s) = frame.get(i) {
                sum += to_f32(s);
                n += 1;
            }
        }
        if n == 0 { 0.0 } else { sum / n as f32 }
    }
}

#[inline]
fn i8_to_f32(s: i8) -> f32 {
    (s as f32 / -(i8::MIN as f32)).clamp(-1.0, 1.0)
}

#[inline]
fn u8_to_f32(s: u8) -> f32 {
    ((s as f32 / u8::MAX as f32) * 2.0 - 1.0).clamp(-1.0, 1.0)
}

#[inline]
fn i16_to_f32(s: i16) -> f32 {
    (s as f32 / -(i16::MIN as f32)).clamp(-1.0, 1.0)
}

#[inline]
fn u16_to_f32(s: u16) -> f32 {
    ((s as f32 / u16::MAX as f32) * 2.0 - 1.0).clamp(-1.0, 1.0)
}

#[inline]
fn i32_to_f32(s: i32) -> f32 {
    (s as f64 / -(i32::MIN as f64)).clamp(-1.0, 1.0) as f32
}

#[inline]
fn f64_to_f32(s: f64) -> f32 {
    s as f32
}

fn format_parec_exit_msg(stderr: &str, read_err: Option<&str>) -> String {
    let stderr = stderr.trim();
    match (stderr.is_empty(), read_err) {
        (false, _) => format!("parec неожиданно завершился: {stderr}"),
        (true, Some(e)) => format!("parec неожиданно завершился (ошибка чтения stdout: {e})"),
        (true, None) => "parec неожиданно завершился (EOF)".to_string(),
    }
}

fn build_mapped_input_stream<T: cpal::SizedSample + Send + 'static>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    ch: usize,
    picks: Vec<usize>,
    mut producer: HeapProd<f32>,
    to_f32: fn(T) -> f32,
    err_fn: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream> {
    Ok(device.build_input_stream(
        config,
        move |data: &[T], _| {
            for frame in data.chunks(ch) {
                let _ = producer.try_push(mono_pick_map(frame, &picks, to_f32));
            }
        },
        err_fn,
        None,
    )?)
}

/// Имя устройства cpal (0.18: через `description()`).
fn dev_name(d: &cpal::Device) -> String {
    d.description().map(|desc| desc.name().to_string()).unwrap_or_else(|_| "?".into())
}

/// Реальное число входных каналов устройства (по default-конфигу — то, что откроем).
/// NB: `supported_input_configs()` у ALSA врёт (рекламирует до 64), поэтому не используем.
fn dev_channels(d: &cpal::Device) -> u16 {
    d.default_input_config().map(|c| c.channels()).unwrap_or(0)
}

/// Префикс имени в конфиге для захвата системного вывода («что слышно в колонках»).
///
/// Пустой остаток (просто `loopback:`) означает устройство вывода по умолчанию.
pub const LOOPBACK_PREFIX: &str = "loopback:";

/// Префикс нативного бэкенда PipeWire (`pw-cat`):
/// - `pw:<node_name>` — физический источник (`Audio/Source`, вкл. 18ch XR18 без блокировки ALSA!),
/// - `pw:sink:<node_name>` — монитор выхода (`Audio/Sink`) или отдельное приложение (`Stream/Output/Audio`).
pub const PIPEWIRE_PREFIX: &str = "pw:";
pub const PIPEWIRE_SINK_PREFIX: &str = "pw:sink:";

/// Префикс устройств JACK / PipeWire-JACK (через `cpal::HostId::Jack`).
pub const JACK_PREFIX: &str = "jack:";

/// Префикс устройств ASIO на Windows (через `cpal::HostId::Asio`, feature `asio`).
pub const ASIO_PREFIX: &str = "asio:";

/// Умеет ли ОС отдавать вывод, если открыть устройство вывода как вход.
///
/// Windows: WASAPI включает `AUDCLNT_STREAMFLAGS_LOOPBACK` прозрачно (cpal, host/wasapi).
/// Linux: тем же занимаются monitor-источники PulseAudio ([`list_pulse_sources`]) и PipeWire ([`list_pipewire_nodes`]), а
/// ALSA-устройство вывода как вход не открыть — там этот путь просто не предлагается.
pub const fn loopback_supported() -> bool {
    cfg!(target_os = "windows")
}

/// Ссылается ли имя устройства из конфига на захват системного вывода.
pub fn is_loopback_name(name: &str) -> bool {
    name.starts_with(LOOPBACK_PREFIX)
}

pub fn is_pipewire_name(name: &str) -> bool {
    name.starts_with(PIPEWIRE_PREFIX)
}

pub fn is_jack_name(name: &str) -> bool {
    name.starts_with(JACK_PREFIX)
}

pub fn is_asio_name(name: &str) -> bool {
    name.starts_with(ASIO_PREFIX)
}

/// Имя устройства без служебного префикса — для показа в GUI.
pub fn display_device_name(name: &str) -> &str {
    name.strip_prefix(LOOPBACK_PREFIX)
        .or_else(|| name.strip_prefix(PIPEWIRE_SINK_PREFIX))
        .or_else(|| name.strip_prefix(PIPEWIRE_PREFIX))
        .or_else(|| name.strip_prefix(JACK_PREFIX))
        .or_else(|| name.strip_prefix(ASIO_PREFIX))
        .unwrap_or(name)
}

/// Список активных звуковых бэкендов на этой платформе/сборке.
pub fn available_backend_names() -> Vec<&'static str> {
    let mut out = Vec::new();
    for h in cpal::available_hosts() {
        let name = h.name();
        if !out.contains(&name) {
            out.push(name);
        }
    }
    if Command::new("pw-cat").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok() {
        out.push("PipeWire");
    }
    if Command::new("parec").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok() {
        out.push("PulseAudio");
    }
    out.push("File");
    out
}

/// Входное устройство cpal с числом каналов.
#[derive(Clone, Debug)]
pub struct DeviceInfo {
    /// Имя для конфига: с префиксом `loopback:`, `jack:`, `asio:` или без (default host).
    pub name: String,
    pub channels: u16,
    /// Это устройство вывода, открываемое как вход (системный звук).
    pub is_loopback: bool,
}

/// Список всех входных устройств `cpal` по всем доступным хостам:
/// default host (ALSA/WASAPI/CoreAudio) + WASAPI loopback + JACK + ASIO.
pub fn list_input_devices() -> Vec<DeviceInfo> {
    let host = cpal::default_host();
    let default_id = host.id();
    let mut out = Vec::new();
    if let Ok(devs) = host.input_devices() {
        for d in devs {
            out.push(DeviceInfo { name: dev_name(&d), channels: dev_channels(&d), is_loopback: false });
        }
    }
    if loopback_supported() {
        match host.output_devices() {
            Ok(devs) => {
                for d in devs {
                    let channels = d.default_output_config().map(|c| c.channels()).unwrap_or(0);
                    out.push(DeviceInfo {
                        name: format!("{LOOPBACK_PREFIX}{}", dev_name(&d)),
                        channels,
                        is_loopback: true,
                    });
                }
            }
            Err(e) => crate::diag::warn("audio", format!("список устройств вывода: {e}")),
        }
    }

    // Дополнительные профессиональные хосты cpal (JACK / PipeWire-JACK, ASIO на Windows)
    for host_id in cpal::available_hosts() {
        if host_id == default_id {
            continue;
        }
        let prefix = match host_id {
            #[cfg(any(target_os = "linux", feature = "jack"))]
            cpal::HostId::Jack => JACK_PREFIX,
            #[cfg(feature = "asio")]
            cpal::HostId::Asio => ASIO_PREFIX,
            _ => continue,
        };
        if let Ok(extra_host) = cpal::host_from_id(host_id) {
            if let Ok(devs) = extra_host.input_devices() {
                for d in devs {
                    out.push(DeviceInfo {
                        name: format!("{prefix}{}", dev_name(&d)),
                        channels: dev_channels(&d),
                        is_loopback: false,
                    });
                }
            }
        }
    }
    out
}

/// Тип узла нативного PipeWire (`pw-dump Node`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PwNodeKind {
    /// Физический вход (`Audio/Source` — микрофон, USB-микшер XR18 на 18 каналов).
    Source,
    /// Монитор выхода (`Audio/Sink` — системный звук с выбранного выхода).
    Sink,
    /// Поток отдельного приложения (`Stream/Output/Audio` — Firefox, Spotify, Reaper и т.д.).
    AppStream,
}

/// Узел нативного PipeWire (`pw-cat` + `pw-dump`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipeWireNode {
    /// Имя в конфиге: `pw:<node.name>` или `pw:sink:<node.name>`.
    pub config_key: String,
    pub node_name: String,
    pub description: String,
    pub kind: PwNodeKind,
    pub channels: u16,
}

impl PipeWireNode {
    pub fn label(&self) -> &str {
        if self.description.is_empty() {
            &self.node_name
        } else {
            &self.description
        }
    }
}

/// Список аудио-узлов нативного PipeWire (`pw-dump Node`).
/// Работает без C-зависимостей на любом современном Linux с PipeWire; на Windows тихо возвращает пустой список.
pub fn list_pipewire_nodes() -> Vec<PipeWireNode> {
    let res = match Command::new("pw-dump").arg("Node").output() {
        Ok(r) => r,
        Err(e) => {
            crate::diag::debug("audio", format!("pw-dump недоступен: {e}"));
            return Vec::new();
        }
    };
    if !res.status.success() {
        return Vec::new();
    }
    parse_pipewire_nodes(&String::from_utf8_lossy(&res.stdout))
}

/// Вытащить строковое значение JSON-поля `"key": "value"` внутри фрагмента `block`.
fn json_str_field(block: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let pos = block.find(&pat)?;
    let rest = &block[pos + pat.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    if !after.starts_with('"') {
        return None;
    }
    let bytes = after.as_bytes();
    let mut out = String::new();
    let mut i = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            out.push(bytes[i + 1] as char);
            i += 2;
        } else if bytes[i] == b'"' {
            return Some(out);
        } else {
            // сохраняем UTF-8 через char slice
            let ch = after[i..].chars().next()?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    None
}

/// Вытащить целочисленное значение JSON-поля `"key": 18` внутри фрагмента `block`.
fn json_u16_field(block: &str, key: &str) -> Option<u16> {
    let pat = format!("\"{key}\"");
    let pos = block.find(&pat)?;
    let rest = &block[pos + pat.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    num_str.parse::<u16>().ok()
}

/// Разобрать вывод `pw-dump Node` в список аудио-узлов (`Audio/Source`, `Audio/Sink`, `Stream/Output/Audio`).
pub fn parse_pipewire_nodes(json_text: &str) -> Vec<PipeWireNode> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    let mut obj_start: Option<usize> = None;

    for (idx, b) in json_text.bytes().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => {
                if depth == 0 {
                    obj_start = Some(idx);
                }
                depth += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    if let Some(start) = obj_start.take() {
                        let block = &json_text[start..=idx];
                        if let Some(node) = parse_single_pw_node(block) {
                            // Не дублируем узлы с одинаковым config_key
                            if !out.iter().any(|n: &PipeWireNode| n.config_key == node.config_key) {
                                out.push(node);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn parse_single_pw_node(block: &str) -> Option<PipeWireNode> {
    let media_class = json_str_field(block, "media.class")?;
    let kind = match media_class.as_str() {
        "Audio/Source" => PwNodeKind::Source,
        "Audio/Sink" => PwNodeKind::Sink,
        "Stream/Output/Audio" => PwNodeKind::AppStream,
        _ => return None,
    };
    let node_name = json_str_field(block, "node.name")?;
    // Не показываем самого себя (bitbybeat-calib / bitbybeat) в списке приложений
    if node_name.starts_with("bitbybeat") {
        return None;
    }
    let description = json_str_field(block, "node.description")
        .or_else(|| json_str_field(block, "application.name"))
        .unwrap_or_else(|| node_name.clone());
    let channels = json_u16_field(block, "audio.channels")
        .or_else(|| json_u16_field(block, "n-output-ports"))
        .filter(|&c| c > 0)
        .unwrap_or(2)
        .clamp(1, 32);

    let config_key = match kind {
        PwNodeKind::Source => format!("{PIPEWIRE_PREFIX}{node_name}"),
        PwNodeKind::Sink | PwNodeKind::AppStream => format!("{PIPEWIRE_SINK_PREFIX}{node_name}"),
    };

    Some(PipeWireNode {
        config_key,
        node_name,
        description,
        kind,
        channels,
    })
}

/// Похоже ли имя на monitor/loopback-источник.
pub fn is_monitor(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("monitor") || n.contains("loopback") || n.starts_with(PIPEWIRE_SINK_PREFIX)
}

/// PulseAudio-источник (в т.ч. `.monitor` выходных устройств).
#[derive(Clone, Debug)]
pub struct PulseSource {
    /// Системное имя для `parec -d` (напр. `alsa_output.pci-...analog-stereo.monitor`).
    pub name: String,
    /// Человекочитаемое описание (напр. «Monitor of Built-in Audio Analog Stereo»).
    pub description: String,
    pub is_monitor: bool,
}

impl PulseSource {
    /// Что показывать в GUI: описание, если есть, иначе имя.
    pub fn label(&self) -> &str {
        if self.description.is_empty() { &self.name } else { &self.description }
    }
}

/// PulseAudio/PipeWire-выход (sink) для воспроизведения калибровочного сигнала через `pacat`.
#[derive(Clone, Debug)]
pub struct PulseSink {
    pub name: String,
    pub description: String,
}

impl PulseSink {
    pub fn label(&self) -> &str {
        if self.description.is_empty() { &self.name } else { &self.description }
    }
}

/// Список выходов PulseAudio/PipeWire через `pactl list sinks`.
pub fn list_pulse_sinks() -> Vec<PulseSink> {
    let res = match std::process::Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["list", "sinks"])
        .output()
    {
        Ok(res) => res,
        Err(e) => {
            crate::diag::debug("audio", format!("pactl list sinks недоступен: {e}"));
            return Vec::new();
        }
    };
    if !res.status.success() {
        let err = String::from_utf8_lossy(&res.stderr);
        crate::diag::warn("audio", format!("pactl list sinks failed: {}", err.trim()));
        return Vec::new();
    }
    parse_pulse_sinks(&String::from_utf8_lossy(&res.stdout))
}

fn parse_pulse_sinks(text: &str) -> Vec<PulseSink> {
    let mut out = Vec::new();
    let mut name: Option<String> = None;
    let mut description = String::new();

    let flush = |name: &mut Option<String>, description: &mut String, out: &mut Vec<PulseSink>| {
        if let Some(n) = name.take() {
            out.push(PulseSink {
                name: n,
                description: std::mem::take(description),
            });
        }
    };

    for line in text.lines() {
        if line.starts_with("Sink #") {
            flush(&mut name, &mut description, &mut out);
        } else if let Some(v) = line.trim().strip_prefix("Name: ") {
            name = Some(v.trim().to_string());
        } else if let Some(v) = line.trim().strip_prefix("Description: ") {
            description = v.trim().to_string();
        }
    }
    flush(&mut name, &mut description, &mut out);
    out
}

/// Список источников PulseAudio через `pactl list sources` (с `LC_ALL=C` для стабильных меток).
/// На Pulse/PipeWire это единственный способ увидеть monitor выходов (cpal/ALSA их не отдаёт),
/// плюс тут есть человекочитаемые Description вместо `hw:CARD=…`.
pub fn list_pulse_sources() -> Vec<PulseSource> {
    let res = match std::process::Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["list", "sources"])
        .output()
    {
        Ok(res) => res,
        Err(e) => {
            crate::diag::debug("audio", format!("pactl недоступен: {e}"));
            return Vec::new();
        }
    };
    if !res.status.success() {
        let err = String::from_utf8_lossy(&res.stderr);
        crate::diag::warn("audio", format!("pactl list sources failed: {}", err.trim()));
        return Vec::new();
    }
    parse_pulse_sources(&String::from_utf8_lossy(&res.stdout))
}

/// Разбор вывода `pactl list sources` (`LC_ALL=C`). Вынесено из [`list_pulse_sources`],
/// чтобы формат можно было проверять тестами без запуска PulseAudio.
fn parse_pulse_sources(text: &str) -> Vec<PulseSource> {
    let mut out = Vec::new();
    let mut name: Option<String> = None;
    let mut description = String::new();
    let mut monitor_of = false;

    let flush = |name: &mut Option<String>, description: &mut String, monitor_of: &mut bool, out: &mut Vec<PulseSource>| {
        if let Some(n) = name.take() {
            let is_monitor = *monitor_of || n.ends_with(".monitor") || is_monitor(&n);
            out.push(PulseSource { name: n, description: std::mem::take(description), is_monitor });
        }
        *monitor_of = false;
    };

    for line in text.lines() {
        if line.starts_with("Source #") {
            flush(&mut name, &mut description, &mut monitor_of, &mut out);
        } else if let Some(v) = line.trim().strip_prefix("Name: ") {
            name = Some(v.trim().to_string());
        } else if let Some(v) = line.trim().strip_prefix("Description: ") {
            description = v.trim().to_string();
        } else if let Some(v) = line.trim().strip_prefix("Monitor of Sink: ") {
            monitor_of = v.trim() != "n/a";
        }
    }
    flush(&mut name, &mut description, &mut monitor_of, &mut out);
    out
}

/// Бэкенд захвата: cpal (ALSA/WASAPI/JACK/ASIO), процесс `parec`/`pw-cat`, либо файловый плеер.
/// Держится живым ради RAII (остановка потока/процесса при drop), напрямую не читается.
#[allow(dead_code)]
enum Backend {
    Cpal(cpal::Stream),
    Process(ProcessCapture),
    File(FileCapture),
}

/// Найти устройство и конфиг по хосту `cpal` (вкл. `jack:`, `asio:` и Windows `loopback:`).
fn resolve_cpal_device(
    device_name: Option<&str>,
) -> Result<(cpal::Device, cpal::SupportedStreamConfig)> {
    let Some(name) = device_name else {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or_else(|| anyhow!("нет входного устройства по умолчанию"))?;
        let cfg = device.default_input_config()?;
        return Ok((device, cfg));
    };

    if is_jack_name(name) {
        #[cfg(any(target_os = "linux", feature = "jack"))]
        {
            let host = cpal::host_from_id(cpal::HostId::Jack)
                .map_err(|e| anyhow!("бэкенд JACK недоступен: {e}"))?;
            let target = display_device_name(name);
            let device = if target.is_empty() {
                host.default_input_device()
                    .ok_or_else(|| anyhow!("нет входного устройства JACK по умолчанию"))?
            } else {
                host.input_devices()?
                    .find(|d| dev_name(d) == target)
                    .ok_or_else(|| anyhow!("JACK устройство не найдено: {target}"))?
            };
            let cfg = device.default_input_config()?;
            return Ok((device, cfg));
        }
        #[cfg(not(any(target_os = "linux", feature = "jack")))]
        {
            return Err(anyhow!("бэкенд JACK не собран (соберите с --features jack)"));
        }
    }

    if is_asio_name(name) {
        #[cfg(feature = "asio")]
        {
            let host = cpal::host_from_id(cpal::HostId::Asio)
                .map_err(|e| anyhow!("бэкенд ASIO недоступен: {e}"))?;
            let target = display_device_name(name);
            let device = if target.is_empty() {
                host.default_input_device()
                    .ok_or_else(|| anyhow!("нет входного устройства ASIO по умолчанию"))?
            } else {
                host.input_devices()?
                    .find(|d| dev_name(d) == target)
                    .ok_or_else(|| anyhow!("ASIO устройство не найдено: {target}"))?
            };
            let cfg = device.default_input_config()?;
            return Ok((device, cfg));
        }
        #[cfg(not(feature = "asio"))]
        {
            return Err(anyhow!("бэкенд ASIO не собран (на Windows соберите с --features asio)"));
        }
    }

    let host = cpal::default_host();
    if !is_loopback_name(name) {
        let device = host
            .input_devices()?
            .find(|d| dev_name(d) == name)
            .ok_or_else(|| anyhow!("устройство не найдено: {name}"))?;
        let cfg = device.default_input_config()?;
        return Ok((device, cfg));
    }

    if !loopback_supported() {
        return Err(anyhow!(
            "захват системного вывода недоступен на этой ОС — выберите monitor-источник PipeWire или PulseAudio"
        ));
    }
    let target = display_device_name(name);
    let device = if target.is_empty() {
        host.default_output_device()
            .ok_or_else(|| anyhow!("нет устройства вывода по умолчанию"))?
    } else {
        host.output_devices()?
            .find(|d| dev_name(d) == target)
            .ok_or_else(|| anyhow!("устройство вывода не найдено: {target}"))?
    };
    let cfg = device.default_output_config()?;
    crate::diag::info("audio", format!("захват системного вывода (loopback): {}", dev_name(&device)));
    Ok((device, cfg))
}

/// Захват через внешний процесс (`parec` или нативный `pw-cat`).
struct ProcessCapture {
    child: Child,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}
impl Drop for ProcessCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Реалтайм-подача аудиофайла (`Source::File`) по кругу со скоростью 48 кГц.
struct FileCapture {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}
impl Drop for FileCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Открытый вход. Держите структуру живой, пока нужен звук.
pub struct AudioInput {
    _backend: Backend,
    pub sample_rate: f32,
    #[allow(dead_code)]
    pub channels: u16,
    pub device_name: String,
}

impl AudioInput {
    /// Открыть источник и пушить моно-сэмплы в `producer`.
    ///
    /// Приоритет:
    /// 1. `pulse_source` → `parec` (PulseAudio/pipewire-pulse, моно),
    /// 2. `device` с префиксом `pw:` / `pw:sink:` → нативный `pw-cat` (многоканальный с `channels_pick`!),
    /// 3. иначе → `cpal` (ALSA/WASAPI/CoreAudio, `jack:`, `asio:`, Windows `loopback:`).
    pub fn open(
        device_name: Option<&str>,
        pulse_source: Option<&str>,
        channels_pick: &[usize],
        producer: HeapProd<f32>,
    ) -> Result<Self> {
        if let Some(src) = pulse_source {
            return Self::open_pulse(src, producer);
        }
        if let Some(dev) = device_name {
            if is_pipewire_name(dev) {
                return Self::open_pipewire(dev, channels_pick, producer);
            }
        }
        Self::open_cpal(device_name, channels_pick, producer)
    }

    /// Открыть аудиофайл (`.wav`, `.mp3`, `.flac`, `.ogg`) и подавать его в реальном времени по кругу.
    pub fn open_file(path: &str, mut producer: HeapProd<f32>) -> Result<Self> {
        let p = std::path::Path::new(path);
        if path.trim().is_empty() || !p.is_file() {
            return Err(anyhow!("аудиофайл не найден: '{path}'"));
        }
        let samples = crate::calib::wav_io::load_audio_mono_48k(p)?;
        if samples.is_empty() {
            return Err(anyhow!("аудиофайл пустой: '{path}'"));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let sr = crate::calib::manifest::CALIB_SAMPLE_RATE;
        let handle = std::thread::spawn(move || {
            const CHUNK: usize = 256;
            let step = std::time::Duration::from_secs_f64(CHUNK as f64 / sr as f64);
            let mut pos = 0usize;
            let mut next = std::time::Instant::now() + step;
            while !stop2.load(Ordering::Relaxed) {
                for _ in 0..CHUNK {
                    let _ = producer.try_push(samples[pos]);
                    pos += 1;
                    if pos >= samples.len() {
                        pos = 0;
                    }
                }
                let now = std::time::Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                } else if now - next > step * 8 {
                    next = now;
                }
                next += step;
            }
        });

        let label = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(path);
        Ok(Self {
            _backend: Backend::File(FileCapture {
                stop,
                handle: Some(handle),
            }),
            sample_rate: sr as f32,
            channels: 1,
            device_name: format!("file:{label}"),
        })
    }

    /// Нативный захват PipeWire через `pw-cat --record --raw` с полной поддержкой многоканальности (`channels_pick`)
    /// и захвата отдельных приложений / выходов (`pw:sink:...`).
    fn open_pipewire(
        spec: &str,
        channels_pick: &[usize],
        mut producer: HeapProd<f32>,
    ) -> Result<Self> {
        let (is_sink, target) = if let Some(rest) = spec.strip_prefix(PIPEWIRE_SINK_PREFIX) {
            (true, rest)
        } else {
            (false, spec.strip_prefix(PIPEWIRE_PREFIX).unwrap_or(spec))
        };

        // Узнаём реальное число каналов узла из pw-dump (для XR18 будет 18, для обычных 2).
        let ch: usize = list_pipewire_nodes()
            .into_iter()
            .find(|n| n.config_key == spec)
            .map(|n| n.channels as usize)
            .unwrap_or(2)
            .clamp(1, 32);

        let picks: Vec<usize> = channels_pick.iter().copied().filter(|&i| i < ch).collect();

        let mut cmd = Command::new("pw-cat");
        cmd.args([
            "-r",
            "--raw",
            "--format",
            "f32",
            "--rate",
            &PULSE_RATE.to_string(),
            "--channels",
            &ch.to_string(),
            "--latency",
            "10ms",
        ]);
        if is_sink {
            cmd.args(["-P", "stream.capture.sink=true"]);
        }
        if !target.is_empty() {
            cmd.args(["--target", target]);
        }
        cmd.arg("-")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| anyhow!("не удалось запустить pw-cat (PipeWire): {e}"))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("нет stdout у pw-cat"))?;
        let stderr = child.stderr.take();

        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            let frame_bytes = ch * 4;
            let mut carry: Vec<u8> = Vec::with_capacity(frame_bytes * 4);
            let mut frame_f32 = vec![0.0f32; ch];
            let mut read_err: Option<String> = None;
            while !stop2.load(Ordering::Relaxed) {
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        carry.extend_from_slice(&buf[..n]);
                        let full = (carry.len() / frame_bytes) * frame_bytes;
                        let mut i = 0;
                        while i < full {
                            for (c, slot) in frame_f32.iter_mut().enumerate() {
                                let o = i + c * 4;
                                *slot = f32::from_le_bytes([
                                    carry[o],
                                    carry[o + 1],
                                    carry[o + 2],
                                    carry[o + 3],
                                ]);
                            }
                            let _ = producer.try_push(mono_pick_map(&frame_f32, &picks, |s| s));
                            i += frame_bytes;
                        }
                        carry.drain(..full);
                    }
                    Err(e) => {
                        read_err = Some(e.to_string());
                        break;
                    }
                }
            }
            if !stop2.load(Ordering::Relaxed) {
                let mut err_text = String::new();
                if let Some(mut err_pipe) = stderr {
                    let _ = err_pipe.read_to_string(&mut err_text);
                }
                let msg = err_text.trim();
                if !msg.is_empty() {
                    crate::diag::error("audio", format!("pw-cat завершился: {msg}"));
                } else if let Some(re) = read_err {
                    crate::diag::error("audio", format!("pw-cat ошибка чтения: {re}"));
                }
            }
        });

        Ok(Self {
            _backend: Backend::Process(ProcessCapture {
                child,
                stop,
                handle: Some(handle),
            }),
            sample_rate: PULSE_RATE as f32,
            channels: ch as u16,
            device_name: spec.to_string(),
        })
    }

    /// Захват Pulse-источника через `parec` (float32le, mono).
    fn open_pulse(source: &str, mut producer: HeapProd<f32>) -> Result<Self> {
        let mut child = Command::new("parec")
            .args([
                "-d",
                source,
                "--format=float32le",
                "--channels=1",
                &format!("--rate={PULSE_RATE}"),
                "--latency-msec=10",
                "-n",
                "bitbybeat",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow!("не удалось запустить parec: {e}"))?;

        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("нет stdout у parec"))?;
        let stderr = child.stderr.take();

        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            let mut carry: Vec<u8> = Vec::with_capacity(4);
            let mut read_err: Option<String> = None;
            while !stop2.load(Ordering::Relaxed) {
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        carry.extend_from_slice(&buf[..n]);
                        let full = carry.len() / 4 * 4;
                        let mut i = 0;
                        while i < full {
                            let s = f32::from_le_bytes([
                                carry[i], carry[i + 1], carry[i + 2], carry[i + 3],
                            ]);
                            let _ = producer.try_push(s);
                            i += 4;
                        }
                        carry.drain(..full);
                    }
                    Err(e) => {
                        read_err = Some(e.to_string());
                        break;
                    }
                }
            }
            if !stop2.load(Ordering::Relaxed) {
                let mut err_text = String::new();
                if let Some(mut err_pipe) = stderr {
                    let _ = err_pipe.read_to_string(&mut err_text);
                }
                crate::diag::error("audio", format_parec_exit_msg(&err_text, read_err.as_deref()));
            }
        });

        Ok(Self {
            _backend: Backend::Process(ProcessCapture { child, stop, handle: Some(handle) }),
            sample_rate: PULSE_RATE as f32,
            channels: 1,
            device_name: format!("pulse:{source}"),
        })
    }

    /// Захват cpal-устройства (ALSA/WASAPI/JACK/ASIO, либо системный вывод в режиме loopback).
    /// `channels_pick` — индексы каналов для анализа; пусто = даунмикс всех в моно.
    fn open_cpal(device_name: Option<&str>, channels_pick: &[usize], producer: HeapProd<f32>) -> Result<Self> {
        let (device, supported) = resolve_cpal_device(device_name)?;
        let name = device_name
            .filter(|n| is_loopback_name(n) || is_jack_name(n) || is_asio_name(n))
            .map(|n| n.to_string())
            .unwrap_or_else(|| dev_name(&device));
        let sample_rate = supported.sample_rate() as f32; // 0.18: SampleRate = u32
        let channels = supported.channels();
        let sample_format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();

        // Xrun (пропуск буфера) — рядовое событие, особенно у loopback на простаивающем
        // выходе; логируем редко, чтобы не топить в нём настоящие отказы устройства.
        let xruns = std::sync::atomic::AtomicU64::new(0);
        let err_fn = move |e: cpal::Error| match e.kind() {
            cpal::ErrorKind::Xrun => {
                let n = xruns.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 || n.is_multiple_of(100) {
                    crate::diag::warn("audio", format!("пропуск буфера (xrun), всего {n}"));
                }
            }
            _ => crate::diag::error("audio", format!("ошибка потока: {e}")),
        };
        let ch = channels as usize;
        // `chunks(0)` паникует, а число каналов приходит от драйвера — не доверяем ему.
        if ch == 0 {
            return Err(anyhow!("устройство {name} сообщило 0 входных каналов"));
        }
        // Нулевая частота дискретизации разошлась бы по DSP делением на ноль (NaN в фильтрах).
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err(anyhow!("устройство {name} сообщило некорректную частоту: {sample_rate}"));
        }

        // Валидные выбранные каналы (в пределах числа каналов устройства); пусто = все.
        let picks: Vec<usize> = channels_pick.iter().copied().filter(|&i| i < ch).collect();

        let stream = match sample_format {
            cpal::SampleFormat::F32 => {
                build_mapped_input_stream(&device, config, ch, picks, producer, |s: f32| s, err_fn)?
            }
            cpal::SampleFormat::F64 => {
                build_mapped_input_stream(&device, config, ch, picks, producer, f64_to_f32, err_fn)?
            }
            cpal::SampleFormat::I32 => {
                build_mapped_input_stream(&device, config, ch, picks, producer, i32_to_f32, err_fn)?
            }
            cpal::SampleFormat::U32 => {
                build_mapped_input_stream(&device, config, ch, picks, producer, |s: u32| cpal::Sample::to_sample::<f32>(s), err_fn)?
            }
            cpal::SampleFormat::I24 => {
                build_mapped_input_stream(&device, config, ch, picks, producer, |s: cpal::I24| cpal::Sample::to_sample::<f32>(s), err_fn)?
            }
            cpal::SampleFormat::U24 => {
                build_mapped_input_stream(&device, config, ch, picks, producer, |s: cpal::U24| cpal::Sample::to_sample::<f32>(s), err_fn)?
            }
            cpal::SampleFormat::I16 => {
                build_mapped_input_stream(&device, config, ch, picks, producer, i16_to_f32, err_fn)?
            }
            cpal::SampleFormat::U16 => {
                build_mapped_input_stream(&device, config, ch, picks, producer, u16_to_f32, err_fn)?
            }
            cpal::SampleFormat::I8 => {
                build_mapped_input_stream(&device, config, ch, picks, producer, i8_to_f32, err_fn)?
            }
            cpal::SampleFormat::U8 => {
                build_mapped_input_stream(&device, config, ch, picks, producer, u8_to_f32, err_fn)?
            }
            other => return Err(anyhow!("неподдерживаемый формат сэмплов: {other:?}")),
        };

        stream.play()?;
        Ok(Self { _backend: Backend::Cpal(stream), sample_rate, channels, device_name: name })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACTL_SAMPLE: &str = "\
Source #0
\tState: SUSPENDED
\tName: alsa_output.pci-0000_00_1f.3.analog-stereo.monitor
\tDescription: Monitor of Built-in Audio Analog Stereo
\tMonitor of Sink: alsa_output.pci-0000_00_1f.3.analog-stereo
Source #1
\tState: RUNNING
\tName: alsa_input.pci-0000_00_1f.3.analog-stereo
\tDescription: Built-in Audio Analog Stereo
\tMonitor of Sink: n/a
";

    #[test]
    fn parses_name_description_and_monitor_flag() {
        let got = parse_pulse_sources(PACTL_SAMPLE);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].name, "alsa_output.pci-0000_00_1f.3.analog-stereo.monitor");
        assert_eq!(got[0].description, "Monitor of Built-in Audio Analog Stereo");
        assert!(got[0].is_monitor);
        assert_eq!(got[1].name, "alsa_input.pci-0000_00_1f.3.analog-stereo");
        assert!(!got[1].is_monitor);
    }

    #[test]
    fn parses_empty_and_garbage_input_without_panicking() {
        assert!(parse_pulse_sources("").is_empty());
        assert!(parse_pulse_sources("no colons here\n\n\t\n").is_empty());
        // Заголовок без Name не должен порождать запись.
        assert!(parse_pulse_sources("Source #0\n\tState: IDLE\n").is_empty());
    }

    #[test]
    fn last_source_is_flushed_without_trailing_header() {
        let got = parse_pulse_sources("Source #0\n\tName: solo\n");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "solo");
    }

    #[test]
    fn label_falls_back_to_name_when_description_is_empty() {
        let s = PulseSource { name: "raw".into(), description: String::new(), is_monitor: false };
        assert_eq!(s.label(), "raw");
        let s = PulseSource { name: "raw".into(), description: "Nice".into(), is_monitor: false };
        assert_eq!(s.label(), "Nice");
    }

    #[test]
    fn mono_pick_averages_all_channels_when_no_picks() {
        assert_eq!(mono_pick(&[1.0, 3.0], &[]), 2.0);
    }

    #[test]
    fn mono_pick_ignores_out_of_range_picks() {
        // Индексы каналов приходят из конфига и могут пережить смену устройства.
        assert_eq!(mono_pick(&[1.0, 3.0], &[1, 99]), 3.0);
        assert_eq!(mono_pick(&[1.0, 3.0], &[99]), 0.0);
    }

    #[test]
    fn mono_pick_on_empty_frame_is_zero() {
        assert_eq!(mono_pick(&[], &[]), 0.0);
    }

    #[test]
    fn mono_pick_map_converts_and_averages() {
        let got = mono_pick_map(&[i16::MIN, 0], &[], i16_to_f32);
        assert!((got - (-0.5)).abs() < 1e-6);

        let picked = mono_pick_map(&[i16::MIN, 0, i16::MAX], &[0, 2, 99], i16_to_f32);
        assert!((picked - (-1.0 + 32767.0 / 32768.0) * 0.5).abs() < 1e-6);

        assert_eq!(mono_pick_map::<i16>(&[], &[], i16_to_f32), 0.0);
        assert_eq!(mono_pick_map(&[i16::MAX], &[99], i16_to_f32), 0.0);
    }

    #[test]
    fn sample_format_conversions_respect_min_zero_max() {
        // i8
        assert_eq!(i8_to_f32(i8::MIN), -1.0);
        assert_eq!(i8_to_f32(0), 0.0);
        assert!((i8_to_f32(i8::MAX) - 127.0 / 128.0).abs() < 1e-6);

        // u8
        assert_eq!(u8_to_f32(u8::MIN), -1.0);
        assert_eq!(u8_to_f32(u8::MAX), 1.0);
        assert!(u8_to_f32(128).abs() < 0.01);

        // i16 (MIN не вылезает за -1.0!)
        assert_eq!(i16_to_f32(i16::MIN), -1.0);
        assert_eq!(i16_to_f32(0), 0.0);
        assert!((i16_to_f32(i16::MAX) - 32767.0 / 32768.0).abs() < 1e-6);

        // u16
        assert_eq!(u16_to_f32(u16::MIN), -1.0);
        assert_eq!(u16_to_f32(u16::MAX), 1.0);
        assert!(u16_to_f32(32768).abs() < 1e-4);

        // i32
        assert_eq!(i32_to_f32(i32::MIN), -1.0);
        assert_eq!(i32_to_f32(0), 0.0);
        assert!((i32_to_f32(i32::MAX) - 1.0).abs() < 1e-6);
        assert!(i32_to_f32(i32::MAX) <= 1.0);

        // f64
        assert_eq!(f64_to_f32(-1.0), -1.0);
        assert_eq!(f64_to_f32(0.0), 0.0);
        assert_eq!(f64_to_f32(1.0), 1.0);
    }

    #[test]
    fn parec_exit_message_includes_stderr_or_fallback() {
        assert_eq!(
            format_parec_exit_msg("  Connection failure  \n", None),
            "parec неожиданно завершился: Connection failure"
        );
        assert_eq!(
            format_parec_exit_msg("", Some("broken pipe")),
            "parec неожиданно завершился (ошибка чтения stdout: broken pipe)"
        );
        assert_eq!(
            format_parec_exit_msg("   ", None),
            "parec неожиданно завершился (EOF)"
        );
    }

    #[test]
    fn loopback_names_round_trip_through_the_prefix() {
        let stored = format!("{LOOPBACK_PREFIX}Динамики (Realtek)");
        assert!(is_loopback_name(&stored));
        assert_eq!(display_device_name(&stored), "Динамики (Realtek)");
        // Пустой остаток = устройство вывода по умолчанию.
        assert!(is_loopback_name(LOOPBACK_PREFIX));
        assert_eq!(display_device_name(LOOPBACK_PREFIX), "");
    }

    #[test]
    fn plain_device_names_are_left_alone() {
        assert!(!is_loopback_name("Mic in at rear panel"));
        assert_eq!(display_device_name("Mic in at rear panel"), "Mic in at rear panel");
        // Устройство, у которого «loopback» просто внутри имени, не префикс.
        assert!(!is_loopback_name("Cable Loopback Input"));
    }

    #[test]
    fn is_monitor_matches_common_names() {
        assert!(is_monitor("alsa_output.stereo.monitor"));
        assert!(is_monitor("Loopback Device"));
        assert!(!is_monitor("Built-in Audio Analog Stereo"));
    }

    #[test]
    fn parses_pulse_sinks_name_and_description() {
        let sample = "\
Sink #105
\tState: RUNNING
\tName: alsa_output.pci-0000_00_1f.3.analog-stereo
\tDescription: Built-in Audio Analog Stereo
Sink #106
\tName: alsa_output.usb-BEHRINGER_X18_XR18.pro-output-0
\tDescription: X18/XR18 Pro
";
        let got = parse_pulse_sinks(sample);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].name, "alsa_output.pci-0000_00_1f.3.analog-stereo");
        assert_eq!(got[0].label(), "Built-in Audio Analog Stereo");
        assert_eq!(got[1].label(), "X18/XR18 Pro");
    }

    #[test]
    fn parses_pipewire_nodes_for_xr18_sink_and_app_stream() {
        let sample = r#"[
          {
            "id": 48,
            "type": "PipeWire:Interface:Node",
            "info": {
              "props": {
                "media.class": "Audio/Sink",
                "audio.channels": 2,
                "node.name": "alsa_output.pci-0000_00_1f.3.analog-stereo",
                "node.description": "Built-in Audio Analog Stereo"
              }
            }
          },
          {
            "id": 53,
            "type": "PipeWire:Interface:Node",
            "info": {
              "props": {
                "media.class": "Audio/Source",
                "audio.channels": 18,
                "node.name": "alsa_input.usb-BEHRINGER_X18_XR18.pro-input-0",
                "node.description": "X18/XR18 Pro 18ch"
              }
            }
          },
          {
            "id": 99,
            "type": "PipeWire:Interface:Node",
            "info": {
              "props": {
                "media.class": "Stream/Output/Audio",
                "audio.channels": 2,
                "node.name": "Firefox",
                "application.name": "Firefox"
              }
            }
          }
        ]"#;
        let nodes = parse_pipewire_nodes(sample);
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes[0].kind, PwNodeKind::Sink);
        assert_eq!(
            nodes[0].config_key,
            "pw:sink:alsa_output.pci-0000_00_1f.3.analog-stereo"
        );
        assert_eq!(nodes[1].kind, PwNodeKind::Source);
        assert_eq!(nodes[1].channels, 18);
        assert_eq!(
            nodes[1].config_key,
            "pw:alsa_input.usb-BEHRINGER_X18_XR18.pro-input-0"
        );
        assert_eq!(nodes[2].kind, PwNodeKind::AppStream);
        assert_eq!(nodes[2].label(), "Firefox");
    }
}
