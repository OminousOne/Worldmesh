use std::fmt::{Display, Write};
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use async_nats::connection;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::routing::get;
use axum::Router;
use tokio::task::JoinHandle;
use tracing::{info, warn};
use worldmesh_core::stats::{self, ProcessTotals};

#[derive(Clone)]
struct ProbeState {
    role: &'static str,
    nats: Arc<OnceLock<async_nats::Client>>,
}

impl ProbeState {
    fn bus_connected(&self) -> bool {
        self.nats
            .get()
            .is_some_and(|client| client.connection_state() == connection::State::Connected)
    }
}

pub(crate) struct Observability {
    nats: Arc<OnceLock<async_nats::Client>>,
    server: JoinHandle<()>,
}

impl Observability {
    pub(crate) async fn start(listen: SocketAddr, role: &'static str) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind(listen)
            .await
            .with_context(|| format!("binding observability endpoint on {listen}"))?;
        let address = listener.local_addr()?;
        let nats = Arc::new(OnceLock::new());
        let app = Router::new()
            .route("/health", get(|| async { "ok" }))
            .route("/ready", get(ready))
            .route("/metrics", get(metrics))
            .with_state(ProbeState {
                role,
                nats: nats.clone(),
            });
        let server = tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app).await {
                warn!(%err, "observability endpoint stopped");
            }
        });
        info!(%role, listen = %address, "observability endpoint listening");
        Ok(Self { nats, server })
    }

    pub(crate) fn track_bus(&self, client: &async_nats::Client) {
        self.nats.get_or_init(|| client.clone());
    }
}

impl Drop for Observability {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn ready(State(state): State<ProbeState>) -> (StatusCode, &'static str) {
    match stats::READINESS.unavailable(state.bus_connected()) {
        Some(reason) => (StatusCode::SERVICE_UNAVAILABLE, reason),
        None => (StatusCode::OK, "ok"),
    }
}

async fn metrics(
    State(state): State<ProbeState>,
) -> ([(header::HeaderName, &'static str); 1], String) {
    let connected = state.bus_connected();
    let ready = stats::READINESS.unavailable(connected).is_none();
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        render_metrics(state.role, connected, ready, stats::process_totals()),
    )
}

fn render_metrics(role: &str, connected: bool, ready: bool, totals: ProcessTotals) -> String {
    let mut out = String::new();
    let (entities, players) = if role == "gateway" {
        (0, totals.entities)
    } else {
        (totals.entities, 0)
    };
    writeln!(
        out,
        "# HELP worldmesh_process_info Worldmesh process role.\n# TYPE worldmesh_process_info gauge\nworldmesh_process_info{{role=\"{role}\"}} 1",
    ).unwrap();
    sample(
        &mut out,
        "ready",
        "gauge",
        "Whether the process is ready to serve its role.",
        u8::from(ready),
    );
    sample(
        &mut out,
        "nats_connected",
        "gauge",
        "Whether the process is connected to NATS.",
        u8::from(connected),
    );
    sample(
        &mut out,
        "entities",
        "gauge",
        "Entities simulated by the group host or tracked by the Spatial Layer Cell.",
        entities,
    );
    sample(
        &mut out,
        "players",
        "gauge",
        "Players connected to this gateway.",
        players,
    );
    for (name, help, received, sent) in [
        (
            "bus_bytes_total",
            "NATS payload bytes received or submitted for sending.",
            totals.bus_in.bytes,
            totals.bus_out.bytes,
        ),
        (
            "bus_messages_total",
            "NATS messages received or submitted for sending.",
            totals.bus_in.messages,
            totals.bus_out.messages,
        ),
        (
            "websocket_bytes_total",
            "WebSocket payload bytes received or submitted for sending.",
            totals.ws_in.bytes,
            totals.ws_out.bytes,
        ),
        (
            "websocket_messages_total",
            "WebSocket messages received or submitted for sending.",
            totals.ws_in.messages,
            totals.ws_out.messages,
        ),
    ] {
        writeln!(
            out,
            "# HELP worldmesh_{name} {help}\n# TYPE worldmesh_{name} counter\nworldmesh_{name}{{direction=\"receive\"}} {received}\nworldmesh_{name}{{direction=\"send\"}} {sent}",
        ).unwrap();
    }
    writeln!(
        out,
        "# HELP worldmesh_tick_duration_seconds Time spent running simulation ticks.\n# TYPE worldmesh_tick_duration_seconds summary\nworldmesh_tick_duration_seconds_sum {}\nworldmesh_tick_duration_seconds_count {}",
        totals.tick_seconds, totals.ticks,
    ).unwrap();
    sample(
        &mut out,
        "tick_duration_seconds_max",
        "gauge",
        "Longest tick in the last reporting interval.",
        totals.max_tick_seconds,
    );
    sample(
        &mut out,
        "actions_delivered_total",
        "counter",
        "Actions applied by this group host.",
        totals.delivered_actions,
    );
    sample(
        &mut out,
        "handoffs_total",
        "counter",
        "Entities handed off by this group host.",
        totals.handoffs,
    );
    sample(
        &mut out,
        "delivery_retries_total",
        "counter",
        "Reliable envelopes sent again.",
        totals.delivery_retries,
    );
    sample(
        &mut out,
        "delivery_timeouts_total",
        "counter",
        "Reliable envelopes that ran out of retries.",
        totals.delivery_timeouts,
    );
    out
}

fn sample(out: &mut String, name: &str, kind: &str, help: &str, value: impl Display) {
    writeln!(
        out,
        "# HELP worldmesh_{name} {help}\n# TYPE worldmesh_{name} {kind}\nworldmesh_{name} {value}"
    )
    .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use worldmesh_core::stats::CounterSample;

    #[test]
    fn the_group_host_metrics_use_totals_and_prometheus_units() {
        let output = render_metrics(
            "group-host",
            true,
            false,
            ProcessTotals {
                entities: 12,
                ticks: 4,
                tick_seconds: 0.125,
                max_tick_seconds: 0.05,
                bus_in: CounterSample {
                    messages: 10,
                    bytes: 500,
                },
                delivered_actions: 9,
                handoffs: 2,
                delivery_retries: 3,
                ..Default::default()
            },
        );
        for line in [
            "worldmesh_process_info{role=\"group-host\"} 1",
            "worldmesh_ready 0",
            "worldmesh_nats_connected 1",
            "worldmesh_entities 12",
            "# TYPE worldmesh_tick_duration_seconds summary",
            "worldmesh_tick_duration_seconds_count 4",
            "worldmesh_tick_duration_seconds_sum 0.125",
            "worldmesh_tick_duration_seconds_max 0.05",
            "# TYPE worldmesh_bus_bytes_total counter",
            "worldmesh_bus_bytes_total{direction=\"receive\"} 500",
            "worldmesh_actions_delivered_total 9",
            "worldmesh_handoffs_total 2",
            "worldmesh_delivery_retries_total 3",
        ] {
            assert!(
                output.lines().any(|sample| sample == line),
                "missing {line}"
            );
        }
    }

    #[tokio::test]
    async fn probes_report_a_live_process_waiting_for_the_bus() {
        let state = ProbeState {
            role: "gateway",
            nats: Arc::new(OnceLock::new()),
        };
        assert_eq!(
            ready(State(state.clone())).await,
            (StatusCode::SERVICE_UNAVAILABLE, "waiting for NATS")
        );
        let (headers, body) = metrics(State(state)).await;
        assert_eq!(headers[0].1, "text/plain; version=0.0.4; charset=utf-8");
        assert!(body.lines().any(|line| line == "worldmesh_ready 0"));
    }
}
