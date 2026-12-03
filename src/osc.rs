//! OSC-выход: один bundle на тик. UDP — send_to без connect (как в alpha / QLC+).

use crate::config::OscCfg;
use crate::diag;
use crate::osc_map::{channels_for_send, is_trigger_address, OscSnapshot, TriggerPulse};
use crate::shared::Shared;
use anyhow::{Context, Result};
use rosc::{encoder, OscBundle, OscMessage, OscPacket, OscTime, OscType};
use std::io::Write;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

enum Transport {
    Udp { socket: UdpSocket, dest: SocketAddr },
    Tcp(TcpStream),
}

struct OscSender {
    transport: Transport,
}

impl OscSender {
    fn connect(cfg: &OscCfg) -> Result<Self> {
        let addr = resolve(&cfg.host, cfg.port)?;
        match cfg.transport {
            crate::config::OscTransport::Udp => {
                let bind_addr = if addr.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
                let socket = UdpSocket::bind(bind_addr).context("OSC UDP bind")?;
                Ok(Self {
                    transport: Transport::Udp { socket, dest: addr },
                })
            }
            crate::config::OscTransport::Tcp => {
                let stream = TcpStream::connect_timeout(&addr, Duration::from_millis(800))
                    .context("OSC TCP connect")?;
                if let Err(e) = stream.set_nodelay(true) {
                    // Не фатально: соединение работает, но пакеты могут буферизоваться Nagle.
                    diag::warn("osc", format!("tcp set_nodelay failed: {e}"));
                }
                Ok(Self { transport: Transport::Tcp(stream) })
            }
        }
    }

    fn send_raw(&mut self, buf: &[u8]) -> Result<()> {
        match &mut self.transport {
            Transport::Udp { socket, dest } => {
                socket.send_to(buf, *dest)?;
            }
            Transport::Tcp(s) => {
                let len = (buf.len() as u32).to_be_bytes();
                s.write_all(&len)?;
                s.write_all(buf)?;
                s.flush()?;
            }
        }
        Ok(())
    }

    fn send_bundle(&mut self, packets: Vec<OscPacket>, timetag: OscTime) -> Result<()> {
        if packets.is_empty() {
            return Ok(());
        }
        let packet = OscPacket::Bundle(OscBundle { timetag, content: packets });
        let buf = encoder::encode(&packet)?;
        self.send_raw(&buf)
    }
}

fn resolve(host: &str, port: u16) -> Result<std::net::SocketAddr> {
    let mut addrs = (host, port).to_socket_addrs().context("OSC resolve")?;
    addrs.next().context("OSC: no addresses")
}

/// Сколько compute-кадров импульс ждёт своей доли такта, прежде чем его выбросить.
/// ~2 с при 120 Гц: фаза двигается только от kick, и если он замолчал, ожидание иначе
/// вечное — очередь растёт, а при возврате фазы копившееся уходит одной вспышкой.
const MAX_PENDING_AGE_FRAMES: u64 = 240;

/// Страховка на случай, если кадры почему-то перестали расти.
const MAX_PENDING_TRIGGERS: usize = 1024;

/// Выбросить импульсы, не дождавшиеся своей фазы. Возвращает число выброшенных.
fn prune_stale_triggers(pending: &mut Vec<TriggerPulse>, frame_id: u64) -> usize {
    let before = pending.len();
    pending.retain(|p| frame_id.saturating_sub(p.frame_id) <= MAX_PENDING_AGE_FRAMES);
    if pending.len() > MAX_PENDING_TRIGGERS {
        let excess = pending.len() - MAX_PENDING_TRIGGERS;
        pending.drain(..excess);
    }
    before - pending.len()
}

fn quantize_phase(phase: f32, grid: f32) -> f32 {
    let g = grid.clamp(0.01, 1.0);
    ((phase / g).round() * g).clamp(0.0, 1.0)
}

/// Только счётчики долей (4/8/16) квантуются по фазовой сетке такта;
/// базовые `kick`/`snare`/`rythm` уходят на ближайшем тике OSC без задержки.
fn is_quantized_trigger(addr: &str) -> bool {
    matches!(
        addr,
        "trigger4k" | "trigger8k" | "trigger16k" | "trigger4s" | "trigger8s" | "trigger16s"
    )
}

/// При `immediate_triggers == true` отдаёт `snapshot.pulses` ровно один раз на `frame_id`,
/// чтобы при `osc_rate > compute_rate` один кадр не порождал дублей.
fn take_immediate_pulses<'a>(
    snapshot: &'a OscSnapshot,
    immediate_triggers: bool,
    last_immediate_frame_id: &mut Option<u64>,
) -> &'a [TriggerPulse] {
    if !immediate_triggers {
        *last_immediate_frame_id = None;
        return &[];
    }
    if *last_immediate_frame_id == Some(snapshot.frame_id) {
        return &[];
    }
    *last_immediate_frame_id = Some(snapshot.frame_id);
    &snapshot.pulses
}

fn sleep_until(deadline: Instant) {
    let now = Instant::now();
    if deadline > now {
        std::thread::sleep(deadline - now);
    }
}

fn osc_msg(addr: &str, args: Vec<OscType>) -> OscPacket {
    OscPacket::Message(OscMessage {
        addr: format!("/{addr}"),
        args,
    })
}

fn osc_float(addr: &str, v: f32) -> OscPacket {
    osc_msg(addr, vec![OscType::Float(v)])
}

/// Собрать один bundle: meta + каналы + квантованные импульсы.
/// `bundleTime` — время compute-кадра (`snapshot.t_mono`); `bundleSendTime` — момент send.
fn build_bundle_packets(
    snapshot: &OscSnapshot,
    pending: &mut Vec<TriggerPulse>,
    osc: &OscCfg,
    bundle_seq: u64,
    send_mono: f64,
) -> Vec<OscPacket> {
    let mut packets = Vec::new();
    let frame_id = snapshot.frame_id;
    let phase_cfg = &osc.phase;

    if osc.bundle_meta {
        packets.push(osc_msg("bundleSeq", vec![OscType::Int(bundle_seq as i32)]));
        packets.push(osc_float("bundleTime", snapshot.t_mono as f32));
        packets.push(osc_msg("bundleFrame", vec![OscType::Int(frame_id as i32)]));
        packets.push(osc_float("bundleSendTime", send_mono as f32));
    }

    let sent = channels_for_send(&snapshot.channels, osc);
    let mut packet_idx_by_addr: std::collections::HashMap<String, usize> =
        std::collections::HashMap::with_capacity(sent.len());
    for (addr, val) in sent {
        let idx = packets.len();
        packets.push(osc_float(&addr, val));
        packet_idx_by_addr.insert(addr, idx);
    }

    pending.retain(|p| {
        if !osc.sends(p.address) {
            return false;
        }
        if is_quantized_trigger(p.address)
            && phase_cfg.quantize_triggers
            && !phase_cfg.immediate_triggers
        {
            let g = phase_cfg.phase_grid.clamp(0.01, 1.0);
            let q = quantize_phase(p.phase, g);
            let cur = quantize_phase(snapshot.beat_phase, g);
            let diff = (q - cur).abs();
            let circ_diff = diff.min(1.0 - diff);
            if circ_diff > g * 0.51 {
                return true;
            }
        }
        if !is_trigger_address(p.address) {
            return false;
        }
        if let Some(&idx) = packet_idx_by_addr.get(p.address) {
            if let Some(OscPacket::Message(m)) = packets.get_mut(idx) {
                if let Some(OscType::Float(v)) = m.args.first_mut() {
                    if *v <= 0.5 {
                        *v = 1.0;
                    }
                }
            }
        } else {
            let idx = packets.len();
            packets.push(osc_float(p.address, 1.0));
            packet_idx_by_addr.insert(p.address.to_string(), idx);
        }
        false
    });

    packets
}

/// Задержка перед повторной попыткой `connect` при обрыве/отказе сокета.
const CONNECT_BACKOFF: Duration = Duration::from_secs(1);

fn should_drop_sender_on_err(transport: crate::config::OscTransport) -> bool {
    matches!(transport, crate::config::OscTransport::Tcp)
}

/// Дедупликатор ошибок OSC: чтобы модальное окно и `diag::error` не бомбили GUI 60 раз/сек
/// при одной и той же проблеме (например, упавший TCP-приёмник или неверный хост).
#[derive(Default)]
struct OscErrorGate {
    last_error: Option<String>,
}

impl OscErrorGate {
    /// Вернёт `true`, если ошибку нужно пропустить в `diag::error` (новая или изменилась).
    fn on_error(&mut self, msg: &str) -> bool {
        if self.last_error.as_deref() == Some(msg) {
            return false;
        }
        self.last_error = Some(msg.to_string());
        true
    }

    /// Вернёт `true`, если до этого была активна ошибка и теперь связь восстановилась.
    fn on_ok(&mut self) -> bool {
        self.last_error.take().is_some()
    }

    fn reset(&mut self) {
        self.last_error = None;
    }
}

fn report_send_err(shared: &Arc<Shared>, gate: &mut OscErrorGate, e: impl std::fmt::Display) {
    let msg = format!("{e}");
    if gate.on_error(&msg) {
        diag::error("osc", &msg);
    }
    shared.metrics.record_osc_err(msg);
}

fn report_send_ok(shared: &Arc<Shared>, gate: &mut OscErrorGate, seq: u64) {
    if gate.on_ok() {
        diag::info("osc", "связь восстановлена");
    }
    shared.metrics.record_osc_ok(seq);
}

pub fn spawn(shared: Arc<Shared>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || run(shared))
}

fn run(shared: Arc<Shared>) {
    let mut sender: Option<OscSender> = None;
    let mut last_key = String::new();
    let mut connect_retry_at: Option<Instant> = None;
    let mut err_gate = OscErrorGate::default();
    let mut pending_triggers: Vec<TriggerPulse> = Vec::new();
    let mut last_immediate_frame_id: Option<u64> = None;
    let mut jitter_ema = 0.0f32;
    let mut stale_dropped = 0usize;
    let bundle_seq = AtomicU64::new(0);

    diag::info("osc", "поток OSC запущен");

    while shared.running.load(Ordering::Acquire) {
        let cfg = shared.config.load();
        let osc = &cfg.osc;
        let rate = cfg.osc_rate_hz.clamp(1.0, 480.0);

        let deadline = if osc.phase.sync_timeline {
            shared.timeline.next_osc_deadline(rate)
        } else {
            Instant::now() + Duration::from_secs_f32(1.0 / rate)
        };

        if osc.enabled {
            let key = format!("{:?}:{}:{}", osc.transport, osc.host, osc.port);
            if key != last_key {
                sender = None;
                last_key = key.clone();
                connect_retry_at = None;
            }
            if sender.is_none() {
                let waiting_backoff =
                    connect_retry_at.is_some_and(|until| Instant::now() < until);
                if !waiting_backoff {
                    match OscSender::connect(osc) {
                        Ok(s) => {
                            diag::info("osc", format!("подключено: {key}"));
                            diag::debug("osc", format!("transport open {key}"));
                            sender = Some(s);
                            connect_retry_at = None;
                        }
                        Err(e) => {
                            report_send_err(&shared, &mut err_gate, e);
                            sender = None;
                            connect_retry_at = Some(Instant::now() + CONNECT_BACKOFF);
                        }
                    }
                }
            } else {
                let _ = shared.trigger_queue.drain();
            }

            let mut drop_sender = false;
            if let Some(s) = sender.as_mut() {
                let snapshot = shared.osc_out.latest();
                let send_mono = shared.timeline.mono_secs();
                let send_latency_ms =
                    ((send_mono - snapshot.t_mono).max(0.0) * 1000.0) as f32;
                shared.metrics.set_osc_send_latency(send_latency_ms);

                pending_triggers.extend(shared.trigger_queue.drain());
                pending_triggers.extend(
                    take_immediate_pulses(
                        &snapshot,
                        osc.phase.immediate_triggers,
                        &mut last_immediate_frame_id,
                    )
                    .iter()
                    .cloned(),
                );
                let dropped = prune_stale_triggers(&mut pending_triggers, snapshot.frame_id);
                if dropped > 0 {
                    stale_dropped += dropped;
                    // Одиночные потери — норма при смене темпа; поток означает, что kick
                    // не детектится и фаза стоит.
                    if stale_dropped == 1 || stale_dropped.is_multiple_of(100) {
                        diag::warn(
                            "osc",
                            format!("импульсов не дождалось своей фазы: {stale_dropped}"),
                        );
                    }
                }

                let seq = bundle_seq.fetch_add(1, Ordering::Relaxed) + 1;
                // OSC immediate: QLC+ (и alpha) ждут (0, 1), не wall-clock NTP.
                let timetag = OscTime::from((0u32, 1u32));
                let packets = build_bundle_packets(
                    &snapshot,
                    &mut pending_triggers,
                    osc,
                    seq,
                    send_mono,
                );

                if !packets.is_empty() {
                    if osc.bundle {
                        match s.send_bundle(packets, timetag) {
                            Ok(()) => report_send_ok(&shared, &mut err_gate, seq),
                            Err(e) => {
                                report_send_err(&shared, &mut err_gate, e);
                                drop_sender = should_drop_sender_on_err(osc.transport);
                            }
                        }
                    } else {
                        let mut ok = true;
                        for pkt in &packets {
                            match encoder::encode(pkt) {
                                Ok(buf) => {
                                    if let Err(e) = s.send_raw(&buf) {
                                        report_send_err(&shared, &mut err_gate, e);
                                        ok = false;
                                        break;
                                    }
                                }
                                Err(e) => {
                                    report_send_err(&shared, &mut err_gate, e);
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if ok {
                            report_send_ok(&shared, &mut err_gate, seq);
                        } else {
                            drop_sender = should_drop_sender_on_err(osc.transport);
                        }
                    }
                }
            }
            if drop_sender {
                sender = None;
            }
        } else {
            sender = None;
            connect_retry_at = None;
            err_gate.reset();
            pending_triggers.clear();
            last_immediate_frame_id = None;
            let _ = shared.trigger_queue.drain();
        }

        sleep_until(deadline);

        let after = Instant::now();
        let lateness_ms = after.saturating_duration_since(deadline).as_secs_f32() * 1000.0;
        jitter_ema = jitter_ema * 0.9 + lateness_ms * 0.1;
        shared.metrics.set_osc_jitter(jitter_ema);
    }

    diag::info("osc", "поток OSC остановлен");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::osc_map::OscChannel;

    fn pulse(address: &'static str, phase: f32, frame_id: u64) -> TriggerPulse {
        TriggerPulse { address, phase, frame_id }
    }

    #[test]
    fn fresh_triggers_are_kept() {
        let mut pending = vec![pulse("kick", 0.0, 100), pulse("snare", 0.25, 120)];
        assert_eq!(prune_stale_triggers(&mut pending, 130), 0);
        assert_eq!(pending.len(), 2);
    }

    #[test]
    fn triggers_that_never_met_their_phase_are_dropped() {
        // Фаза стоит на месте (kick не детектится) — импульс ждал бы вечно.
        let mut pending = vec![pulse("snare", 0.75, 10), pulse("snare", 0.75, 900)];
        assert_eq!(prune_stale_triggers(&mut pending, 1000), 1);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].frame_id, 900);
    }

    #[test]
    fn queue_is_capped_even_if_frame_ids_do_not_advance() {
        let mut pending: Vec<_> = (0..MAX_PENDING_TRIGGERS + 50)
            .map(|i| pulse("snare", 0.5, i as u64))
            .collect();
        let dropped = prune_stale_triggers(&mut pending, 0);
        assert_eq!(dropped, 50);
        assert_eq!(pending.len(), MAX_PENDING_TRIGGERS);
        // Выбрасываем самые старые, свежие остаются.
        assert_eq!(pending[0].frame_id, 50);
    }

    #[test]
    fn pruning_an_empty_queue_is_a_no_op() {
        let mut pending: Vec<TriggerPulse> = Vec::new();
        assert_eq!(prune_stale_triggers(&mut pending, 5000), 0);
    }

    #[test]
    fn quantize_snaps_to_the_grid_and_stays_in_range() {
        assert_eq!(quantize_phase(0.26, 0.25), 0.25);
        assert_eq!(quantize_phase(0.4, 0.25), 0.5);
        assert_eq!(quantize_phase(1.4, 0.25), 1.0);
        assert_eq!(quantize_phase(-0.3, 0.25), 0.0);
        // Нулевой шаг сетки не должен давать деление на ноль.
        assert!(quantize_phase(0.5, 0.0).is_finite());
    }

    fn snapshot_with(beat_phase: f32, frame_id: u64) -> OscSnapshot {
        OscSnapshot {
            frame_id,
            t_mono: 0.0,
            beat_phase,
            channels: vec![OscChannel {
                address: "low".into(),
                value: 0.5,
            }],
            pulses: Vec::new(),
        }
    }

    fn find_float_msgs(packets: &[OscPacket], addr: &str) -> Vec<f32> {
        packets
            .iter()
            .filter_map(|p| match p {
                OscPacket::Message(m) if m.addr == addr => match m.args.first() {
                    Some(OscType::Float(v)) => Some(*v),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    #[test]
    fn quantized_pulse_waits_until_its_slice_of_the_bar_comes_round() {
        let cfg = Config::default();
        let snap = snapshot_with(0.0, 10);
        let mut pending = vec![pulse("trigger4k", 0.75, 10)];

        let packets = build_bundle_packets(&snap, &mut pending, &cfg.osc, 1, 0.0);
        // Фаза ещё не подошла: импульс остался в очереди и не отправлен.
        assert_eq!(pending.len(), 1);
        assert!(find_float_msgs(&packets, "/trigger4k").is_empty());

        let snap = snapshot_with(0.75, 11);
        let packets = build_bundle_packets(&snap, &mut pending, &cfg.osc, 2, 0.0);
        assert!(pending.is_empty());
        assert_eq!(find_float_msgs(&packets, "/trigger4k"), vec![1.0]);
    }

    #[test]
    fn kick_snare_rythm_send_immediately_regardless_of_beat_phase() {
        let cfg = Config::default();
        assert!(cfg.osc.phase.quantize_triggers);
        assert!(!cfg.osc.phase.immediate_triggers);

        let snap = snapshot_with(0.0, 10);
        let mut pending = vec![
            pulse("kick", 0.75, 10),
            pulse("snare", 0.5, 10),
            pulse("rythm", 0.25, 10),
        ];

        let packets = build_bundle_packets(&snap, &mut pending, &cfg.osc, 1, 0.0);
        assert!(pending.is_empty());
        assert_eq!(find_float_msgs(&packets, "/kick"), vec![1.0]);
        assert_eq!(find_float_msgs(&packets, "/snare"), vec![1.0]);
        assert_eq!(find_float_msgs(&packets, "/rythm"), vec![1.0]);
    }

    #[test]
    fn bundle_updates_existing_channel_in_place_without_duplicates() {
        let cfg = Config::default();
        let mut snap = snapshot_with(0.75, 11);
        snap.channels.push(OscChannel { address: "trigger4k".into(), value: 0.0 });
        snap.channels.push(OscChannel { address: "kick".into(), value: 0.0 });

        let mut pending = vec![
            pulse("trigger4k", 0.75, 10),
            pulse("trigger4k", 0.75, 11),
            pulse("kick", 0.75, 10),
        ];

        let packets = build_bundle_packets(&snap, &mut pending, &cfg.osc, 1, 0.0);
        assert!(pending.is_empty());
        assert_eq!(find_float_msgs(&packets, "/trigger4k"), vec![1.0]);
        assert_eq!(find_float_msgs(&packets, "/kick"), vec![1.0]);
    }

    #[test]
    fn immediate_triggers_do_not_repeat_same_frame_id() {
        let mut snap = snapshot_with(0.25, 42);
        snap.pulses.push(pulse("kick", 0.25, 42));
        let mut last_id = None;

        // Первый тик OSC на frame_id=42 — забираем импульс.
        let first = take_immediate_pulses(&snap, true, &mut last_id);
        assert_eq!(first.len(), 1);
        assert_eq!(last_id, Some(42));

        // Повторный тик OSC при неизменном frame_id=42 (osc_rate > compute_rate) — пусто.
        let second = take_immediate_pulses(&snap, true, &mut last_id);
        assert!(second.is_empty());

        // Новый кадр frame_id=43 — снова отдаём.
        snap.frame_id = 43;
        let third = take_immediate_pulses(&snap, true, &mut last_id);
        assert_eq!(third.len(), 1);
        assert_eq!(last_id, Some(43));

        // Выключение immediate_triggers сбрасывает маркер, повторное включение на том же кадре сработает.
        assert!(take_immediate_pulses(&snap, false, &mut last_id).is_empty());
        assert_eq!(last_id, None);
        assert_eq!(take_immediate_pulses(&snap, true, &mut last_id).len(), 1);
    }

    #[test]
    fn disabled_address_drops_its_pending_pulses() {
        let mut cfg = Config::default();
        cfg.osc.set_sends("kick", false);
        let snap = snapshot_with(0.0, 10);
        let mut pending = vec![pulse("kick", 0.0, 10)];

        let packets = build_bundle_packets(&snap, &mut pending, &cfg.osc, 1, 0.0);
        assert!(pending.is_empty());
        assert!(find_float_msgs(&packets, "/kick").is_empty());
    }

    #[test]
    fn error_gate_suppresses_duplicates_until_change_or_recovery() {
        let mut gate = OscErrorGate::default();
        // Пока ошибок не было — on_ok не шумит про восстановление.
        assert!(!gate.on_ok());

        // Первая ошибка проходит, повтор той же глушится.
        assert!(gate.on_error("connection refused"));
        assert!(!gate.on_error("connection refused"));
        assert!(!gate.on_error("connection refused"));

        // Другой текст ошибки снова проходит и потом глушится.
        assert!(gate.on_error("broken pipe"));
        assert!(!gate.on_error("broken pipe"));

        // Успешная отправка фиксирует восстановление ровно один раз.
        assert!(gate.on_ok());
        assert!(!gate.on_ok());

        // После восстановления та же ошибка снова проходит.
        assert!(gate.on_error("broken pipe"));

        // reset молча сбрасывает без «связь восстановлена».
        gate.reset();
        assert!(!gate.on_ok());
        assert!(gate.on_error("broken pipe"));
    }

    #[test]
    fn tcp_errors_drop_sender_while_udp_errors_keep_socket() {
        use crate::config::OscTransport;
        assert!(should_drop_sender_on_err(OscTransport::Tcp));
        assert!(!should_drop_sender_on_err(OscTransport::Udp));
    }
}
