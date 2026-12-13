//! Per-process metrics for the debug graphs: CPU, memory, bus and WebSocket traffic, and
//! (for groups and Spatial Layer Cells) how long each tick takes. Every process publishes its own once a
//! second; the gateway adds NATS's numbers and forwards everything to players.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::protocol::{ProcessStats, Rate};
use crate::subjects::STATS;
use crate::time;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::bus;

/// Running totals of messages and bytes.
pub struct Counter {
    msgs: AtomicU64,
    bytes: AtomicU64,
}

impl Default for Counter {
    fn default() -> Self {
        Self::new()
    }
}

impl Counter {
    pub const fn new() -> Self {
        Self {
            msgs: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        }
    }

    pub fn add(&self, bytes: usize) {
        self.msgs.fetch_add(1, Relaxed);
        self.bytes.fetch_add(bytes as u64, Relaxed);
    }

    pub fn totals(&self) -> CounterSample {
        CounterSample {
            messages: self.msgs.load(Relaxed),
            bytes: self.bytes.load(Relaxed),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct CounterSample {
    pub messages: u64,
    pub bytes: u64,
}

impl CounterSample {
    fn rate(self, last: &mut Self, secs: f32) -> Rate {
        let previous = std::mem::replace(last, self);
        Rate {
            msgs: self.messages.saturating_sub(previous.messages) as f32 / secs,
            bytes: self.bytes.saturating_sub(previous.bytes) as f32 / secs,
        }
    }
}

/// Bus messages received and published by this process.
pub static BUS_IN: Counter = Counter::new();
pub static BUS_OUT: Counter = Counter::new();
/// WebSocket messages from and to players (gateway only).
pub static WS_IN: Counter = Counter::new();
pub static WS_OUT: Counter = Counter::new();
/// Players connected (gateway), entities simulated (group) or held (Spatial Layer Cell).
pub static PLAYERS: AtomicU64 = AtomicU64::new(0);
/// Spatial Layer Cell: sense questions answered. (Groups count per group, in group.rs: one
/// process can run many.)
pub static QUERIES: AtomicU64 = AtomicU64::new(0);
/// Spatial Layer Cell: views built, area effects passed on, and players watching right now.
pub static VIEWS: AtomicU64 = AtomicU64::new(0);
pub static AREAS: AtomicU64 = AtomicU64::new(0);
pub static VIEWERS: AtomicU64 = AtomicU64::new(0);
/// Spatial Layer Cell and gateway: sure envelopes sent again, and given up on. (Groups count
/// per group.)
pub static RESENT: AtomicU64 = AtomicU64::new(0);
pub static LOST: AtomicU64 = AtomicU64::new(0);

static TICK_US_SUM: AtomicU64 = AtomicU64::new(0);
static TICK_US_MAX: AtomicU64 = AtomicU64::new(0);
static TICK_COUNT: AtomicU64 = AtomicU64::new(0);
static LAST_TICK_US_MAX: AtomicU64 = AtomicU64::new(0);
static DELIVERED_ACTIONS: AtomicU64 = AtomicU64::new(0);
static HANDOFFS: AtomicU64 = AtomicU64::new(0);
static GROUP_RETRIES: AtomicU64 = AtomicU64::new(0);
static GROUP_TIMEOUTS: AtomicU64 = AtomicU64::new(0);

/// Add a group's counters to its host's totals before reporting or retiring the group.
pub fn record_group_work(actions: u64, handoffs: u64, retries: u64, timeouts: u64) {
    DELIVERED_ACTIONS.fetch_add(actions, Relaxed);
    HANDOFFS.fetch_add(handoffs, Relaxed);
    GROUP_RETRIES.fetch_add(retries, Relaxed);
    GROUP_TIMEOUTS.fetch_add(timeouts, Relaxed);
}

/// Counters for one process. Scraping them does not consume the debug panel's samples.
#[derive(Default)]
pub struct ProcessTotals {
    pub entities: u64,
    pub bus_in: CounterSample,
    pub bus_out: CounterSample,
    pub ws_in: CounterSample,
    pub ws_out: CounterSample,
    pub ticks: u64,
    pub tick_seconds: f64,
    pub max_tick_seconds: f64,
    pub delivered_actions: u64,
    pub handoffs: u64,
    pub delivery_retries: u64,
    pub delivery_timeouts: u64,
}

pub fn process_totals() -> ProcessTotals {
    ProcessTotals {
        entities: PLAYERS.load(Relaxed),
        bus_in: BUS_IN.totals(),
        bus_out: BUS_OUT.totals(),
        ws_in: WS_IN.totals(),
        ws_out: WS_OUT.totals(),
        ticks: TICK_COUNT.load(Relaxed),
        tick_seconds: TICK_US_SUM.load(Relaxed) as f64 / 1_000_000.0,
        max_tick_seconds: LAST_TICK_US_MAX.load(Relaxed) as f64 / 1_000_000.0,
        delivered_actions: DELIVERED_ACTIONS.load(Relaxed),
        handoffs: HANDOFFS.load(Relaxed),
        delivery_retries: RESENT.load(Relaxed) + GROUP_RETRIES.load(Relaxed),
        delivery_timeouts: LOST.load(Relaxed) + GROUP_TIMEOUTS.load(Relaxed),
    }
}

/// How long a process can report ready without a fresh assignment or control check.
const READINESS_TTL: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
enum RoleState {
    Waiting(&'static str),
    ReadyUntil(Instant),
    Draining,
}

/// Role readiness in a process running one Worldmesh role.
pub struct Readiness(Mutex<RoleState>);

impl Readiness {
    const fn new() -> Self {
        Self(Mutex::new(RoleState::Waiting("starting")))
    }

    pub fn reset(&self) {
        *self.0.lock().unwrap() = RoleState::Waiting("starting");
    }

    pub fn waiting(&self, reason: &'static str) {
        self.update(RoleState::Waiting(reason));
    }

    pub fn refresh(&self) {
        self.update(RoleState::ReadyUntil(Instant::now() + READINESS_TTL));
    }

    pub fn drain(&self) {
        *self.0.lock().unwrap() = RoleState::Draining;
    }

    fn update(&self, next: RoleState) {
        let mut current = self.0.lock().unwrap();
        if !matches!(*current, RoleState::Draining) {
            *current = next;
        }
    }

    /// The first reason the process cannot serve work, if any.
    pub fn unavailable(&self, bus_connected: bool) -> Option<&'static str> {
        self.unavailable_at(bus_connected, Instant::now())
    }

    fn unavailable_at(&self, bus_connected: bool, now: Instant) -> Option<&'static str> {
        match *self.0.lock().unwrap() {
            RoleState::Draining => Some("draining"),
            _ if !bus_connected => Some("waiting for NATS"),
            RoleState::Waiting(reason) => Some(reason),
            RoleState::ReadyUntil(until) if now < until => None,
            RoleState::ReadyUntil(_) => Some("waiting for fresh world state"),
        }
    }
}

pub static READINESS: Readiness = Readiness::new();

/// A group or Spatial Layer Cell spent `took` on one tick.
pub fn record_tick(took: Duration) {
    let us = took.as_micros() as u64;
    TICK_US_SUM.fetch_add(us, Relaxed);
    TICK_US_MAX.fetch_max(us, Relaxed);
    TICK_COUNT.fetch_add(1, Relaxed);
}

/// Publish this process's stats once a second, forever.
pub fn spawn_reporter(nats: async_nats::Client, role: &'static str, id: u32) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        let mut last = Instant::now();
        let mut last_cpu = cpu_time();
        let mut last_bus_in = CounterSample::default();
        let mut last_bus_out = CounterSample::default();
        let mut last_ws_in = CounterSample::default();
        let mut last_ws_out = CounterSample::default();
        let mut last_kinds = [CounterSample::default(); bus::MsgKind::ALL.len()];
        let (mut last_ticks, mut last_sum, mut last_resent, mut last_lost) = (0, 0, 0, 0);
        loop {
            interval.tick().await;
            let now = Instant::now();
            let secs = now.duration_since(last).as_secs_f32().max(0.001);
            last = now;

            let cpu = cpu_time();
            let cpu_pct = match (last_cpu, cpu) {
                // A thread that exited takes its time with it; never report negative use.
                (Some(before), Some(after)) => {
                    Some(after.saturating_sub(before).as_secs_f32() / secs * 100.0)
                }
                _ => None,
            };
            last_cpu = cpu;

            let delta = |counter: &AtomicU64, previous: &mut u64| {
                let current = counter.load(Relaxed);
                current.saturating_sub(std::mem::replace(previous, current))
            };
            let ticks = delta(&TICK_COUNT, &mut last_ticks);
            let sum = delta(&TICK_US_SUM, &mut last_sum);
            let max = TICK_US_MAX.swap(0, Relaxed);
            LAST_TICK_US_MAX.store(max, Relaxed);
            let stats = ProcessStats {
                role: role.to_string(),
                id,
                cpu_pct,
                mem_mb: rss_mb(),
                bus_in: BUS_IN.totals().rate(&mut last_bus_in, secs),
                bus_out: BUS_OUT.totals().rate(&mut last_bus_out, secs),
                ws_in: WS_IN.totals().rate(&mut last_ws_in, secs),
                ws_out: WS_OUT.totals().rate(&mut last_ws_out, secs),
                players: PLAYERS.load(Relaxed) as u32,
                tick_ms_avg: (ticks > 0).then(|| sum as f32 / ticks as f32 / 1000.0),
                tick_ms_max: (ticks > 0).then(|| max as f32 / 1000.0),
                load_pct: (ticks > 0).then(|| load_pct(sum, ticks)),
                queries: QUERIES.swap(0, Relaxed) as f32 / secs,
                views: VIEWS.swap(0, Relaxed) as f32 / secs,
                areas: AREAS.swap(0, Relaxed) as f32 / secs,
                viewers: VIEWERS.load(Relaxed) as u32,
                resent: delta(&RESENT, &mut last_resent) as f32 / secs,
                lost: delta(&LOST, &mut last_lost) as f32 / secs,
                bus_kinds: bus::MsgKind::ALL
                    .iter()
                    .zip(&bus::OUT_BY_KIND)
                    .zip(&mut last_kinds)
                    .map(|((kind, counter), previous)| {
                        (
                            kind.name().to_string(),
                            counter.totals().rate(previous, secs).bytes,
                        )
                    })
                    .collect(),
                ..ProcessStats::default()
            };
            bus::publish(&nats, STATS.to_string(), &stats).await;
        }
    });
}

/// Load: the average share of a tick spent working, in %, from `ticks` ticks totalling `sum_us`.
pub fn load_pct(sum_us: u64, ticks: u64) -> f32 {
    sum_us as f32 / ticks as f32 / 1000.0 / time::tick_ms() as f32 * 100.0
}

/// CPU time this process has used. Linux only (the server runs in Docker).
fn cpu_time() -> Option<Duration> {
    threads_cpu_time().or_else(process_cpu_time)
}

/// Sum of every thread's on-CPU time, in ns (precise enough for tiny loads).
fn threads_cpu_time() -> Option<Duration> {
    let mut ns = 0u64;
    for task in std::fs::read_dir("/proc/self/task").ok()? {
        let Ok(text) = std::fs::read_to_string(task.ok()?.path().join("schedstat")) else {
            continue;
        };
        ns += text.split_whitespace().next()?.parse::<u64>().ok()?;
    }
    (ns > 0).then(|| Duration::from_nanos(ns))
}

/// User + system time from /proc/self/stat (10 ms resolution).
fn process_cpu_time() -> Option<Duration> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Skip "pid (command name) "; the name may contain spaces. Field 3 (state) is then
    // index 0, so utime (field 14) and stime (field 15) are at 11 and 12.
    let fields: Vec<&str> = stat
        .get(stat.rfind(')')? + 2..)?
        .split_whitespace()
        .collect();
    let clock_ticks: u64 =
        fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
    Some(Duration::from_millis(clock_ticks * 10)) // 100 clock ticks per second on Linux
}

/// Resident memory in MB. Linux only.
fn rss_mb() -> Option<f32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kb: f32 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024.0)
}

/// NATS's own numbers, from its monitoring endpoint (`host:port`, e.g. `nats:8222`).
pub struct NatsMonitor {
    addr: String,
    /// Time and totals (in msgs, out msgs, in bytes, out bytes) at the last sample.
    last: Option<(Instant, [f64; 4])>,
}

impl NatsMonitor {
    pub fn new(addr: String) -> Self {
        Self { addr, last: None }
    }

    /// NATS as one more process in the graphs: CPU, memory, and messages in (published
    /// to it) and out (delivered to subscribers) per second.
    pub async fn sample(&mut self) -> Option<ProcessStats> {
        let body = http_get(&self.addr, "/varz").await?;
        let v: serde_json::Value = serde_json::from_slice(&body).ok()?;
        let num = |key: &str| v.get(key).and_then(|x| x.as_f64()).unwrap_or(0.0);
        let totals = [
            num("in_msgs"),
            num("out_msgs"),
            num("in_bytes"),
            num("out_bytes"),
        ];
        let now = Instant::now();
        let (bus_in, bus_out) = match self.last.replace((now, totals)) {
            Some((then, prev)) => {
                let secs = now.duration_since(then).as_secs_f64().max(0.001);
                let per_sec = |i: usize| ((totals[i] - prev[i]).max(0.0) / secs) as f32;
                (
                    Rate {
                        msgs: per_sec(0),
                        bytes: per_sec(2),
                    },
                    Rate {
                        msgs: per_sec(1),
                        bytes: per_sec(3),
                    },
                )
            }
            None => (Rate::default(), Rate::default()),
        };
        Some(ProcessStats {
            role: "nats".to_string(),
            cpu_pct: Some(num("cpu") as f32),
            mem_mb: Some((num("mem") / 1024.0 / 1024.0) as f32),
            bus_in,
            bus_out,
            ..ProcessStats::default()
        })
    }
}

/// Minimal HTTP GET (the monitoring endpoint is plain HTTP on the private network).
async fn http_get(addr: &str, path: &str) -> Option<Vec<u8>> {
    let request = async {
        let mut stream = tokio::net::TcpStream::connect(addr).await.ok()?;
        let req = format!("GET {path} HTTP/1.0\r\nHost: {addr}\r\n\r\n");
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.ok()?;
        let body = buf.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
        Some(buf[body..].to_vec())
    };
    tokio::time::timeout(Duration::from_millis(500), request)
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_requires_nats_and_fresh_role_state_and_stays_off_during_a_drain() {
        let readiness = Readiness::new();
        let now = Instant::now();
        assert_eq!(
            readiness.unavailable_at(false, now),
            Some("waiting for NATS")
        );
        assert_eq!(readiness.unavailable_at(true, now), Some("starting"));
        readiness.waiting("waiting for a world assignment");
        assert_eq!(
            readiness.unavailable_at(true, now),
            Some("waiting for a world assignment")
        );
        readiness.update(RoleState::ReadyUntil(now + READINESS_TTL));
        assert_eq!(readiness.unavailable_at(true, now), None);
        assert_eq!(
            readiness.unavailable_at(false, now),
            Some("waiting for NATS")
        );
        assert_eq!(
            readiness.unavailable_at(true, now + READINESS_TTL),
            Some("waiting for fresh world state")
        );

        readiness.drain();
        readiness.refresh();
        readiness.waiting("waiting for a world assignment");
        assert_eq!(readiness.unavailable(true), Some("draining"));
        assert_eq!(readiness.unavailable(false), Some("draining"));
    }

    #[test]
    fn counters_keep_their_totals_when_debug_rates_are_sampled() {
        let counter = Counter::new();
        let mut previous = CounterSample::default();
        counter.add(50);
        counter.add(150);
        let rate = counter.totals().rate(&mut previous, 2.0);
        assert_eq!((rate.msgs, rate.bytes), (1.0, 100.0));
        assert_eq!(counter.totals().bytes, 200);

        counter.add(30);
        let rate = counter.totals().rate(&mut previous, 1.0);
        assert_eq!((rate.msgs, rate.bytes), (1.0, 30.0));
        assert_eq!(counter.totals().messages, 3);
        assert_eq!(counter.totals().bytes, 230);
    }
}
