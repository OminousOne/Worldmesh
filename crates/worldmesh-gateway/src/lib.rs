//! Gateway: holds players' WebSockets.
//!
//! - A player's inputs and commands go to their entity (`entity.<id>`): the bus delivers them
//!   to whichever Server Entity Group simulates it, wherever that is. They arrive as JSON, are
//!   checked against the world's input and command types, and travel on as MessagePack.
//!   Both are sure to arrive: the gateway sends each command again until the player's group
//!   confirms it, and does the same for each player's latest input (a newer one replaces it:
//!   only the input in force matters, and the group ignores one older than what it applied).
//! - Every tick it tells the Spatial Layer Cells where each player is looking, and puts each
//!   player's snapshot together from what those cells send back. A player's view can cover the
//!   areas of several cells; the gateway merges their parts.
//! - Joins go to the orchestrator (it picks the group); leaves go to every group.
//! - Every connection goes through the world's connect function first (token, headers and
//!   where it came from): it turns the connection away, or names the account, which the
//!   world's join function then sees. A connection turned away gets `Rejected` and is closed,
//!   before it costs a player id.
//! - A named account also gets a session: when the socket closes, the player's entity stays
//!   in the world for `leave_after`, and a connection with the same account takes it back,
//!   through any gateway without joining again. The holding gateway stops reporting and
//!   commanding the entity before its replacement takes over. After the grace period, the
//!   next connection can restore a saved character under a new entity id.
//!
//! The gateway runs no game code but the world's connect and join functions. Components and
//! events pass through as bytes (decoded to JSON, by name, only for players who asked for
//! JSON snapshots).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use tokio::sync::{broadcast, mpsc, Notify};
use tracing::{debug, info, warn};

use crate::snapshot::Encoder;
use worldmesh_core::config::WorldConfig;
use worldmesh_core::protocol::{
    AckTo, Acks, Address, Assignment, ClientMsg, DebugCommand, DebugReport, EntityId,
    JoinRequest, Kind, PlayerArrival, PlayerIdRequest, PlayerIds, PlayerLeave, ProcessStats,
    SessionChange, SessionOwner, SessionReply, SessionRequest, SessionResult, SessionStart,
    SenseDebug, ServerMsg, SnapshotEntity, SpatialViews, StreamKind, StreamMsg, ViewEntity, Viewer,
    Viewers, WireEvent,
};
use worldmesh_core::reliable::{Target, Unconfirmed};
use worldmesh_core::subjects::{
    entity_subject, gateway_acks_subject, gateway_ids_subject, gateway_views_subject,
    random_gateway_id, ASSIGNMENTS, DEBUG_COMMANDS, DEBUG_REPORTS, JOINS,
    session_replies_subject, PLAYER_IDS, PLAYER_LEAVES, SESSIONS, STATS, VIEWERS,
};
use worldmesh_sim::world::{Account, Connect, Player, Rules};
pub mod snapshot;

use worldmesh_core::shutdown::Shutdown;
use worldmesh_core::views::{from_player, from_player_sequence, merge_view, player_session};
use worldmesh_core::{bus, codec, stats, time};

/// Longest to wait after a tick boundary for every Spatial Layer Cell's views (they wait up
/// to 40 ms for the groups first). Normally everything arrives within a few ms.
const MERGE_TIMEOUT: Duration = Duration::from_millis(60);
/// A player missing from their own view for this many 1 s checks is re-joined.
const REJOIN_AFTER_CHECKS: u32 = 3;
/// Inputs may be scheduled at most this far ahead.
const MAX_INPUT_LEAD_MS: u64 = 5000;
/// With fewer player ids than this left, ask the orchestrator for more...
const IDS_LOW: usize = 16;
/// ...this many at a time.
const IDS_BLOCK: u32 = 32;
/// How long a connecting player waits for an id (only without an orchestrator) before the
/// gateway gives up on them.
const ID_WAIT: Duration = Duration::from_secs(5);

/// Player ids from the orchestrator, waiting for players to connect. Every gateway gets its
/// own, so any number of gateways can run at once without two giving out the same id.
#[derive(Default)]
struct IdPool {
    ids: Mutex<VecDeque<EntityId>>,
    /// The highest id we've been given. We tell the orchestrator, so even a restarted one
    /// never gives anyone those again.
    highest: AtomicU32,
    arrived: Notify,
    /// Running low: ask now, not at the next once-a-second round.
    low: Notify,
}

impl IdPool {
    fn add(&self, ids: PlayerIds) {
        if ids.count == 0 {
            return;
        }
        let last = ids.first.saturating_add(ids.count - 1);
        self.ids.lock().unwrap().extend(ids.first..=last);
        self.highest.fetch_max(last, Ordering::Relaxed);
        self.arrived.notify_waiters();
    }

    /// How many to ask for: a block when running low, otherwise none.
    fn wanted(&self) -> u32 {
        if self.ids.lock().unwrap().len() < IDS_LOW {
            IDS_BLOCK
        } else {
            0
        }
    }

    /// The next id for a connecting player, waiting for one if need be.
    async fn take(&self) -> Option<EntityId> {
        let deadline = tokio::time::Instant::now() + ID_WAIT;
        loop {
            let arrived = self.arrived.notified();
            tokio::pin!(arrived);
            arrived.as_mut().enable();
            let (id, left) = {
                let mut ids = self.ids.lock().unwrap();
                (ids.pop_front(), ids.len())
            };
            if left < IDS_LOW {
                self.low.notify_one();
            }
            if id.is_some() {
                return id;
            }
            if tokio::time::timeout_at(deadline, arrived).await.is_err() {
                return None;
            }
        }
    }
}

/// How a gateway runs.
#[derive(Debug, Clone)]
pub struct GatewayOptions {
    /// Address to listen on, like `0.0.0.0:8080`. Players connect to `/ws`.
    pub listen: String,
    /// NATS monitoring address (`host:8222`), to include the bus's own numbers in the stats.
    pub nats_monitor: Option<String>,
    /// Accept debug panel commands (scaling, fake lag, bus encoding) from any connected
    /// player. For development only.
    pub allow_debug: bool,
    /// How long a player's entity stays in the world after their socket closes, for them to
    /// come back to (worlds whose connect function names an account: see [`Sessions`]).
    /// Players without an account leave at once, whatever this says.
    pub leave_after: Duration,
}

impl Default for GatewayOptions {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:8080".into(),
            nats_monitor: None,
            allow_debug: false,
            leave_after: Duration::from_secs(30),
        }
    }
}

/// A connected player: where to send their snapshots, and where their view is centred.
struct Client {
    conn: ConnId,
    tx: mpsc::UnboundedSender<Bytes>,
    at: (f32, f32, f32),
    /// Whether their own entity was in their last view.
    present: bool,
    /// Optimized snapshots (binary, only what changed), whether to include debug traffic, and
    /// whether to send every process's numbers once a second (for the debug panel).
    compact: bool,
    debug: bool,
    stats: bool,
    encoder: Encoder,
}

mod limits;
mod sessions;

pub use limits::GatewayLimits;
use limits::{oversized_close, Traffic};
use sessions::{ConnId, Revoked, Sessions};

#[derive(Clone)]
struct AppState {
    drain: Arc<Drain>,
    nats: async_nats::Client,
    rules: Arc<Rules>,
    config: WorldConfig,
    options: GatewayOptions,
    limits: GatewayLimits,
    /// Encoded messages for every player (assignment changes).
    out: broadcast::Sender<Bytes>,
    /// This gateway's id: random, so any number can run.
    gateway: u32,
    ids: Arc<IdPool>,
    /// Latest encoded assignment, sent to players as they connect.
    ownership: Arc<Mutex<Option<Bytes>>>,
    clients: Arc<Mutex<BTreeMap<EntityId, Client>>>,
    /// Players' commands, and each player's latest input, until their group confirms them.
    sure: Arc<Mutex<Unconfirmed>>,
    /// Accounts' sessions: entities waiting for a player to come back.
    sessions: Arc<Mutex<Sessions>>,
    /// Serializes reports and input publication with a revocation.
    publication: Arc<tokio::sync::Mutex<()>>,
}

/// A gateway process.
#[derive(Default)]
struct Drain {
    started: AtomicBool,
    working: AtomicUsize,
}

impl Drain {
    fn track(self: &Arc<Self>) -> DrainGuard {
        self.working.fetch_add(1, Ordering::SeqCst);
        DrainGuard(self.clone())
    }
}

struct DrainGuard(Arc<Drain>);

impl Drop for DrainGuard {
    fn drop(&mut self) {
        self.0.working.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Run a gateway with the default inbound WebSocket limits.
pub async fn run(
    nats: async_nats::Client,
    rules: Arc<Rules>,
    options: GatewayOptions,
) -> Result<()> {
    run_with_limits(nats, rules, options, GatewayLimits::default()).await
}

/// Run a gateway with custom inbound WebSocket limits.
pub async fn run_with_limits(
    nats: async_nats::Client,
    rules: Arc<Rules>,
    options: GatewayOptions,
    limits: GatewayLimits,
) -> Result<()> {
    bus::with_protocol(
        &nats,
        bus::ProtocolRole::Gateway,
        run_gateway(nats.clone(), rules, options, limits),
    )
    .await
}

async fn run_gateway(
    nats: async_nats::Client,
    rules: Arc<Rules>,
    options: GatewayOptions,
    limits: GatewayLimits,
) -> Result<()> {
    let mut shutdown = Shutdown::listen()?;
    let listener = tokio::net::TcpListener::bind(&options.listen).await?;
    stats::READINESS.waiting("waiting for a world assignment");
    let drain = Arc::new(Drain::default());
    let mut tasks = tokio::task::JoinSet::new();
    let config = rules.config;
    let gateway_id = random_gateway_id();
    let (out, _) = broadcast::channel::<Bytes>(64);
    let ownership = Arc::new(Mutex::new(None::<Bytes>));
    let clients: Arc<Mutex<BTreeMap<EntityId, Client>>> = Arc::default();
    let publication = Arc::new(tokio::sync::Mutex::new(()));

    // Each Spatial Layer Cell's latest views; wake the merge loop when some arrive.
    let latest: Arc<Mutex<BTreeMap<u32, SpatialViews>>> = Arc::default();
    let arrived = Arc::new(Notify::new());
    let mut views =
        bus::subscribe::<SpatialViews>(&nats, &gateway_views_subject(gateway_id)).await?;
    {
        let (latest, arrived) = (latest.clone(), arrived.clone());
        tasks.spawn(async move {
            while let Some(v) = views.recv().await {
                latest.lock().unwrap().insert(v.spatial, v);
                arrived.notify_one();
            }
        });
    }

    // Player ids: whatever the orchestrator sends us, and once a second (or when running low)
    // what we want and the highest we hold.
    let ids = Arc::new(IdPool::default());
    let mut ids_in = bus::subscribe::<PlayerIds>(&nats, &gateway_ids_subject(gateway_id)).await?;
    {
        let ids = ids.clone();
        tasks.spawn(async move {
            while let Some(block) = ids_in.recv().await {
                ids.add(block);
            }
        });
    }
    {
        let (ids, nats) = (ids.clone(), nats.clone());
        tasks.spawn(async move {
            let mut every_second = tokio::time::interval(Duration::from_secs(1));
            let mut asked: Option<Instant> = None;
            loop {
                let low = tokio::select! {
                    _ = every_second.tick() => false,
                    _ = ids.low.notified() => true,
                };
                let count = ids.wanted();
                // When running low, ask at once, but not again before the answer is back.
                if low
                    && (count == 0
                        || asked.is_some_and(|t| t.elapsed() < Duration::from_millis(500)))
                {
                    continue;
                }
                if count > 0 {
                    asked = Some(Instant::now());
                }
                let request = PlayerIdRequest {
                    gateway: gateway_id,
                    count,
                    above: ids.highest.load(Ordering::Relaxed),
                };
                bus::publish(&nats, PLAYER_IDS.to_string(), &request).await;
            }
        });
    }

    // Debug reports from every process, collected until the next merged tick. Only while a
    // player here has debug traffic on: with many gateways, they'd otherwise all get every
    // process's report every tick.
    let reports: Arc<Mutex<Vec<DebugReport>>> = Arc::default();
    {
        let (reports, clients, nats) = (reports.clone(), clients.clone(), nats.clone());
        tasks.spawn(async move {
            let mut feed: Option<mpsc::UnboundedReceiver<DebugReport>> = None;
            let mut check = tokio::time::interval(Duration::from_millis(500));
            loop {
                tokio::select! {
                    _ = check.tick() => {
                        let wanted = clients.lock().unwrap().values().any(|c| c.debug);
                        feed = follow(&nats, DEBUG_REPORTS, wanted, feed).await;
                        if feed.is_none() {
                            reports.lock().unwrap().clear();
                        }
                    }
                    r = next(&mut feed) => match r {
                        Some(r) => {
                            let mut list = reports.lock().unwrap();
                            list.push(r);
                            if list.len() > 2000 {
                                list.drain(..1000); // no ticks merged lately: don't grow forever
                            }
                        }
                        None => feed = None,
                    },
                }
            }
        });
    }

    // Forward assignment changes to every player; remember the Spatial Layer Cells in use.
    let in_use: Arc<Mutex<Vec<u32>>> = Arc::default();
    let mut assignments = bus::subscribe::<Assignment>(&nats, ASSIGNMENTS).await?;
    {
        let (ownership, out, in_use, ids) =
            (ownership.clone(), out.clone(), in_use.clone(), ids.clone());
        tasks.spawn(async move {
            let mut term = 0;
            while let Some(assignment) = assignments.recv().await {
                if assignment.term < term {
                    continue;
                }
                term = assignment.term;
                bus::set_binary(assignment.binary_bus);
                bus::set_fake_loss(assignment.fake_loss);
                *in_use.lock().unwrap() = assignment.spatial.clone();
                let have_group = assignment
                    .groups
                    .iter()
                    .any(|id| !assignment.draining_groups.contains(id));
                let have_cell = assignment
                    .spatial
                    .iter()
                    .any(|id| !assignment.draining_spatial.contains(id));
                if !have_group || !have_cell {
                    stats::READINESS
                        .waiting("waiting for a Server Entity Group and Spatial Layer Cell");
                } else if ids.highest.load(Ordering::Relaxed) == 0 {
                    stats::READINESS.waiting("waiting for player ids");
                } else {
                    stats::READINESS.refresh();
                }
                let Ok(encoded) = serde_json::to_vec(&ServerMsg::Ownership(assignment)) else {
                    continue;
                };
                let encoded = Bytes::from(encoded);
                let mut cached = ownership.lock().unwrap();
                if cached.as_ref() != Some(&encoded) {
                    *cached = Some(encoded.clone());
                    let _ = out.send(encoded);
                }
            }
        });
    }

    // Every process's latest stats; once a second, add NATS's own and send them to the players
    // who asked (the debug panel does). Only listened to while someone here wants them.
    stats::spawn_reporter(nats.clone(), "gateway", gateway_id);
    {
        let (clients, nats) = (clients.clone(), nats.clone());
        let nats_monitor = options.nats_monitor.clone();
        tasks.spawn(async move {
            let mut feed: Option<mpsc::UnboundedReceiver<ProcessStats>> = None;
            let mut latest: BTreeMap<(String, u32), (Instant, ProcessStats)> = BTreeMap::new();
            let mut nats_monitor = nats_monitor.map(stats::NatsMonitor::new);
            let mut every_second = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    s = next(&mut feed) => match s {
                        Some(s) => {
                            latest.insert((s.role.clone(), s.id), (Instant::now(), s));
                        }
                        None => feed = None,
                    },
                    _ = every_second.tick() => {
                        let wanted = clients.lock().unwrap().values().any(|c| c.stats);
                        feed = follow(&nats, STATS, wanted, feed).await;
                        if feed.is_none() {
                            latest.clear();
                            continue;
                        }
                        latest.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(3));
                        let mut processes: Vec<ProcessStats> = latest.values().map(|(_, s)| s.clone()).collect();
                        if let Some(nats_stats) = match nats_monitor.as_mut() {
                            Some(monitor) => monitor.sample().await,
                            None => None,
                        } {
                            processes.push(nats_stats);
                        }
                        if let Ok(encoded) = serde_json::to_vec(&ServerMsg::Stats { processes }) {
                            let encoded = Bytes::from(encoded);
                            for c in clients.lock().unwrap().values().filter(|c| c.stats) {
                                let _ = c.tx.send(encoded.clone());
                            }
                        }
                    }
                }
            }
        });
    }

    // Once per tick: tell the Spatial Layer Cells where everyone is looking, then as soon as
    // every reporting cell has sent its views for this tick (or after MERGE_TIMEOUT), put each
    // player's snapshot together and send it.
    {
        let (latest, clients, reports, in_use, nats) = (
            latest.clone(),
            clients.clone(),
            reports.clone(),
            in_use.clone(),
            nats.clone(),
        );
        let (rules, publication) = (rules.clone(), publication.clone());
        tasks.spawn(async move {
            // Last tick each cell's events were forwarded for, so none goes out twice.
            let mut forwarded: BTreeMap<u32, u64> = BTreeMap::new();
            loop {
                tokio::time::sleep(time::until_next_tick()).await;
                let tick = time::current_tick();
                let viewers = {
                    let _publishing = publication.lock().await;
                    publish_viewers(&nats, gateway_id, tick, &clients).await
                };
                let mut own_streams: Vec<StreamMsg> = in_use
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|&s| StreamMsg {
                        from: 0,
                        to: s,
                        kind: StreamKind::Viewers,
                        n: viewers.len() as u32,
                    })
                    .collect();

                let deadline = tokio::time::Instant::now() + MERGE_TIMEOUT;
                loop {
                    let ready = {
                        let latest = latest.lock().unwrap();
                        let recent: Vec<&SpatialViews> = latest
                            .values()
                            .filter(|v| v.tick + time::ticks_in(1000) >= tick)
                            .collect();
                        !recent.is_empty() && recent.iter().all(|v| v.tick >= tick)
                    };
                    if ready {
                        break;
                    }
                    if tokio::time::timeout_at(deadline, arrived.notified())
                        .await
                        .is_err()
                    {
                        let behind: Vec<String> = latest
                            .lock()
                            .unwrap()
                            .values()
                            .filter(|v| v.tick < tick)
                            .map(|v| format!("{:04x}@{}", v.spatial, v.tick))
                            .collect();
                        debug!(tick, ?behind, "stopped waiting for views");
                        break;
                    }
                }

                let (mut bus, mut streams) = (Vec::new(), Vec::new());
                for r in reports.lock().unwrap().drain(..) {
                    bus.extend(r.bus);
                    streams.extend(r.streams);
                }
                streams.append(&mut own_streams);

                let fresh: Vec<SpatialViews> = {
                    let mut latest = latest.lock().unwrap();
                    latest.retain(|_, v| v.tick + time::ticks_in(2000) >= tick); // forget cells silent for 2 s
                    latest
                        .values()
                        .filter(|v| v.tick + 2 >= tick)
                        .cloned()
                        .collect()
                };
                // Events are forwarded once per cell update, never twice.
                let new_events: BTreeSet<u32> = fresh
                    .iter()
                    .filter(|v| forwarded.get(&v.spatial).is_none_or(|&t| v.tick > t))
                    .map(|v| v.spatial)
                    .collect();
                for v in &fresh {
                    forwarded.insert(v.spatial, v.tick);
                }

                let mut clients = clients.lock().unwrap();
                for (&player, client) in clients.iter_mut() {
                    let (entities, events, senses) = merge_view(player, &fresh, &new_events);
                    let me = entities.iter().find(|e| e.id == player);
                    client.present = me.is_some();
                    if let Some(me) = me {
                        client.at = (me.x, me.y, me.z);
                    }
                    // Debug traffic only for players looking at it.
                    let (senses, bus, streams) = if client.debug {
                        (&senses[..], &bus[..], &streams[..])
                    } else {
                        (&[][..], &[][..], &[][..])
                    };
                    let encoded = if client.compact {
                        client
                            .encoder
                            .encode(player, tick, &entities, &events, senses, bus, streams)
                    } else {
                        json_snapshot(&rules, tick, &entities, &events, senses, bus, streams)
                    };
                    let _ = client.tx.send(Bytes::from(encoded));
                }
            }
        });
    }

    // Commands and latest inputs: confirmations from groups, and copies of what they haven't
    // confirmed in time.
    let sure: Arc<Mutex<Unconfirmed>> = Arc::default();
    {
        let (sure, nats, publication) = (sure.clone(), nats.clone(), publication.clone());
        let mut acks = bus::subscribe::<Acks>(&nats, &gateway_acks_subject(gateway_id)).await?;
        tasks.spawn(async move {
            loop {
                tokio::select! {
                    Some(a) = acks.recv() => {
                        let mut sure = sure.lock().unwrap();
                        for key in a.envelopes {
                            sure.confirm(a.by, key);
                        }
                    }
                    _ = tokio::time::sleep(time::until_next_tick()) => {
                        let _publishing = publication.lock().await;
                        let due = {
                            let mut sure = sure.lock().unwrap();
                            let due = sure.due(time::current_tick());
                            let (resent, lost) = sure.take_counts();
                            stats::RESENT.fetch_add(resent, Ordering::Relaxed);
                            stats::LOST.fetch_add(lost, Ordering::Relaxed);
                            due
                        };
                        for env in &due.lost {
                            warn!(player = env.from.id, "a player message was never confirmed by the player's group");
                        }
                        for (subject, env) in due.resend {
                            bus::publish(&nats, subject, &env).await;
                        }
                    }
                }
            }
        });
    }

    let sessions: Arc<Mutex<Sessions>> = Arc::default();
    let mut replies =
        bus::subscribe::<SessionReply>(&nats, &session_replies_subject(gateway_id)).await?;

    let state = AppState {
        nats: nats.clone(),
        rules,
        config,
        drain: drain.clone(),
        options: options.clone(),
        limits,
        out,
        gateway: gateway_id,
        ids,
        ownership,
        clients,
        sure: sure.clone(),
        sessions: sessions.clone(),
        publication,
    };

    {
        let state = state.clone();
        tasks.spawn(async move {
            let mut every_second = tokio::time::interval(Duration::from_secs(1));
            let mut releases = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = every_second.tick() => {
                        let _publishing = state.publication.lock().await;
                        let reports = state.sessions.lock().unwrap().reports();
                        for report in reports {
                            bus::publish(&state.nats, SESSIONS.to_owned(), &report).await;
                        }
                    }
                    Some(reply) = replies.recv() => match reply.result {
                        SessionResult::Release { id, expire } => {
                            let state = state.clone();
                            releases.spawn(async move { release_session(state, reply.account, reply.owner, id, expire).await });
                        }
                        result => state.sessions.lock().unwrap().reply(reply.owner, result),
                    },
                    Some(_) = releases.join_next(), if !releases.is_empty() => {}
                }
            }
        });
    }

    let app = Router::new()
        .route("/ws", get(ws_handler))
        .route("/health", get(|| async { "ok" }))
        .with_state(state);

    info!(gateway = format!("{gateway_id:08x}"), listen = %options.listen, "gateway listening");
    let signal_drain = drain.clone();
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        if let Err(err) = shutdown.wait().await {
            warn!(%err, "gateway shutdown signal failed");
        }
        signal_drain.started.store(true, Ordering::SeqCst);
        stats::READINESS.drain();
        info!(
            gateway = format!("{gateway_id:08x}"),
            "gateway is draining existing connections"
        );
    })
    .await?;
    loop {
        if sessions.lock().unwrap().drained()
            && sure.lock().unwrap().is_empty()
            && drain.working.load(Ordering::SeqCst) == 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    nats.flush().await?;
    Ok(())
}

async fn publish_viewers(
    nats: &async_nats::Client,
    gateway: u32,
    tick: u64,
    clients: &Mutex<BTreeMap<EntityId, Client>>,
) -> Vec<Viewer> {
    let viewers: Vec<_> = clients
        .lock()
        .unwrap()
        .iter()
        .map(|(&player, c)| Viewer {
            player,
            x: c.at.0,
            y: c.at.1,
            z: c.at.2,
        })
        .collect();
    bus::publish(
        nats,
        VIEWERS.to_owned(),
        &Viewers {
            gateway,
            tick,
            viewers: viewers.clone(),
        },
    )
    .await;
    viewers
}

async fn release_session(
    state: AppState,
    account: String,
    owner: SessionOwner,
    id: EntityId,
    expire: bool,
) {
    let _cleanup = state.drain.track();
    let revoked;
    let at;
    {
        let _publishing = state.publication.lock().await;
        revoked = state.sessions.lock().unwrap().revoke(&account, owner, id);
        match &revoked {
            Revoked::Working | Revoked::Stale => return,
            Revoked::Done { at: previous, .. } => at = *previous,
            Revoked::Begin(local) => {
                at = match local {
                    Some(local) => {
                        let mut clients = state.clients.lock().unwrap();
                        let at = if clients
                            .get(&id)
                            .is_some_and(|c| c.conn.0 == owner.connection)
                        {
                            clients.remove(&id).map_or(local.at, |c| c.at)
                        } else {
                            local.at
                        };
                        local.kick.notify_one();
                        at
                    }
                    None => (0.0, 0.0, 0.0),
                };
                publish_viewers(
                    &state.nats,
                    state.gateway,
                    time::current_tick(),
                    &state.clients,
                )
                .await;
            }
        }
    }
    if let Revoked::Begin(local) = revoked {
        // An expired grant can have placed a saved character before the socket was installed.
        // Expiry ends this id permanently, so the holding gateway sends Leave even then.
        let left = expire;
        if local.is_some() || left {
            while state.sure.lock().unwrap().any_from(id) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if left {
                leave(&state.nats, &state.sure, id).await;
            }
        }
        // The old gateway's last report must be on the bus before the new one can start.
        while let Err(err) = state.nats.flush().await {
            warn!(%err, "flushing a revoked player session failed, retrying");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        state.sessions.lock().unwrap().released(owner, at, left);
    } else if expire && matches!(revoked, Revoked::Done { left: true, .. }) {
        // The coordinator still holds the old id in its closing state.
        leave(&state.nats, &state.sure, id).await;
    }
    bus::publish(
        &state.nats,
        SESSIONS.to_owned(),
        &SessionRequest {
            account,
            owner,
            change: SessionChange::Released {
                x: at.0,
                y: at.1,
                z: at.2,
            },
        },
    )
    .await;
}

async fn claim_session(
    state: &AppState,
    account: &str,
    owner: SessionOwner,
) -> Option<SessionResult> {
    let mut waiting = state.sessions.lock().unwrap().wait(owner);
    let request = SessionRequest {
        account: account.to_owned(),
        owner,
        change: SessionChange::Claim,
    };
    let result = tokio::time::timeout(Duration::from_secs(12), async {
        let mut retry = tokio::time::interval(Duration::from_millis(250));
        loop {
            tokio::select! {
                result = &mut waiting => break result.ok(),
                _ = retry.tick() => bus::publish(&state.nats, SESSIONS.to_owned(), &request).await,
            }
        }
    })
    .await;
    if result.is_err() {
        state
            .sessions
            .lock()
            .unwrap()
            .reply(owner, SessionResult::Superseded);
    }
    result.ok().flatten()
}

/// A snapshot as JSON: each entity's kind and components, and each event, by name, decoded
/// from MessagePack.
fn json_snapshot(
    rules: &Rules,
    tick: u64,
    entities: &[ViewEntity],
    events: &[WireEvent],
    senses: &[SenseDebug],
    bus: &[worldmesh_core::protocol::BusMsg],
    streams: &[StreamMsg],
) -> Vec<u8> {
    let entities = entities
        .iter()
        .map(|e| SnapshotEntity {
            id: e.id,
            x: e.x,
            y: e.y,
            z: e.z,
            group: e.group,
            spatial: e.spatial,
            player: e.player,
            kind: rules.kind_name(e.kind).to_string(),
            view: e
                .parts
                .iter()
                .filter_map(|(c, bytes)| {
                    Some((
                        rules.component(*c)?.name.to_string(),
                        codec::bytes_to_json(bytes),
                    ))
                })
                .collect::<serde_json::Map<_, _>>()
                .into(),
        })
        .collect();
    let events = events
        .iter()
        .filter_map(|e| Some(serde_json::json!({ "name": rules.message(e.msg)?.name, "data": codec::bytes_to_json(&e.body) })))
        .collect();
    let msg = ServerMsg::Snapshot {
        tick,
        entities,
        events,
        senses: senses.to_vec(),
        bus: bus.to_vec(),
        streams: streams.to_vec(),
    };
    serde_json::to_vec(&msg).unwrap_or_default()
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let guard = state.drain.track();
    if state.drain.started.load(Ordering::SeqCst) {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let connect = connection(&headers, query, from.to_string());
    let ws = state.limits.apply(ws);
    match state.rules.connect(&connect) {
        Ok(account) => ws.on_upgrade(move |socket| async move {
            let _guard = guard;
            handle_socket(socket, state, account).await;
        }),
        Err(reason) => {
            debug!(reason, from = %from, "the world's connect function turned a connection away");
            ws.on_upgrade(move |socket| async move {
                let _guard = guard;
                reject(socket, reason).await;
            })
        }
    }
}

/// What the world's connect function sees: the request's headers (lowercase names), its query
/// parameters, where it came from, and the token from `?token=` or an `Authorization: Bearer`
/// header.
fn connection(headers: &HeaderMap, query: BTreeMap<String, String>, from: String) -> Connect {
    let headers: BTreeMap<String, String> = headers
        .iter()
        .filter_map(|(name, value)| {
            Some((
                name.as_str().to_lowercase(),
                value.to_str().ok()?.to_string(),
            ))
        })
        .collect();
    let token = query.get("token").cloned().or_else(|| {
        headers
            .get("authorization")?
            .strip_prefix("Bearer ")
            .map(str::to_string)
    });
    Connect {
        token,
        query,
        headers,
        from: Some(from),
    }
}

/// A player's entity leaves the world. Nobody will confirm their commands or input either.
async fn leave(nats: &async_nats::Client, sure: &Arc<Mutex<Unconfirmed>>, id: EntityId) {
    sure.lock()
        .unwrap()
        .retain(|env| env.to != Address::Entity { id });
    bus::publish(nats, PLAYER_LEAVES.to_owned(), &PlayerLeave { id }).await;
}

/// Tell a connection the world turned away why, then close it. No player id is taken and no
/// join is published, so a rejected connection costs nothing but the handshake.
async fn reject(mut socket: WebSocket, reason: String) {
    if let Ok(bytes) = serde_json::to_vec(&ServerMsg::Rejected { reason }) {
        stats::WS_OUT.add(bytes.len());
        let _ = socket.send(Message::Binary(bytes.into())).await;
    }
    let _ = socket.close().await;
}

/// Where and as what the world's join function puts a joining player, as a join request for
/// the orchestrator.
fn join_request(
    rules: &Rules,
    gateway: u32,
    player: &Player,
    owner: Option<SessionOwner>,
) -> Option<JoinRequest> {
    let spawn = rules.join(player);
    let (kind, parts) = rules.encode_spawn(&spawn)?;
    Some(JoinRequest {
        owner,
        id: player.id,
        gateway,
        x: spawn.x,
        y: spawn.y,
        z: spawn.z,
        kind,
        parts,
    })
}

async fn handle_socket(socket: WebSocket, state: AppState, account: Account) {
    let conn = state.sessions.lock().unwrap().connection();
    let kick = Arc::new(Notify::new());
    let named = (!account.is_empty()).then(|| sessions::owner(state.gateway, conn));
    let (id, start, generation, mut at) = if let Some(owner) = named {
        match claim_session(&state, account.as_str(), owner).await {
            Some(SessionResult::Granted {
                id,
                start,
                generation,
                x,
                y,
                z,
            }) => (id, start, generation, (x, y, z)),
            _ => return,
        }
    } else {
        let Some(id) = state.ids.take().await else {
            warn!("no player ids from the orchestrator for 5 s");
            return;
        };
        (id, SessionStart::Fresh, 0, (0.0, 0.0, 0.0))
    };
    let arrival = sessions::arrival(start, generation);
    let player = Player::new(id, account);
    let join = if start == SessionStart::Fresh {
        let Some(join) = join_request(&state.rules, state.gateway, &player, named) else {
            warn!(
                id,
                "the world's join function returned an unknown kind or an invalid component"
            );
            return;
        };
        at = (join.x, join.y, join.z);
        Some(join)
    } else {
        None
    };

    let (mut sender, mut receiver) = socket.split();
    let welcome = ServerMsg::Welcome {
        id,
        tick_ms: time::tick_ms(),
        world: state.config,
        pos_scale: state.config.pos_scale(),
        game: state.rules.welcome().clone(),
        schema: state.rules.schema(),
    };
    let Ok(welcome) = serde_json::to_vec(&welcome) else {
        return;
    };
    stats::WS_OUT.add(welcome.len());
    if sender.send(Message::Binary(welcome.into())).await.is_err() {
        return;
    }
    let ownership = state.ownership.lock().unwrap().clone();
    if let Some(ownership) = ownership {
        stats::WS_OUT.add(ownership.len());
        if sender.send(Message::Binary(ownership)).await.is_err() {
            return;
        }
    }

    let mut broadcasts = state.out.subscribe();
    let (tx, mut snapshots) = mpsc::unbounded_channel::<Bytes>();
    {
        let _publishing = state.publication.lock().await;
        if let Some(owner) = named {
            if !state.sessions.lock().unwrap().start(
                player.account.to_string(),
                owner,
                id,
                at,
                kick.clone(),
            ) {
                return;
            }
        }
        state.clients.lock().unwrap().insert(
            id,
            Client {
                conn,
                tx,
                at,
                present: false,
                compact: false,
                debug: false,
                stats: false,
                encoder: Encoder::new(state.config.pos_scale(), state.config.depth != 0),
            },
        );
        if let Some(join) = &join {
            bus::publish(&state.nats, JOINS.to_owned(), join).await;
        }
        if let Some(owner) = named {
            if !matches!(arrival, PlayerArrival::Spawned) {
                send_player_envelope(&state, player_session(id, generation, arrival, true)).await;
            }
            bus::publish(
                &state.nats,
                SESSIONS.to_owned(),
                &SessionRequest {
                    account: player.account.to_string(),
                    owner,
                    change: SessionChange::Attached,
                },
            )
            .await;
        }
    }
    info!(id, account = %player.account, ?start, "player connected");
    stats::PLAYERS.fetch_add(1, Ordering::Relaxed);

    let mut check = tokio::time::interval(Duration::from_secs(1));
    let mut missing_checks = 0u32;
    let mut sequence = 0u32;
    let mut traffic = Traffic::new(state.limits);

    let close = loop {
        let outgoing = tokio::select! {
            biased;
            _ = kick.notified() => break None,
            incoming = receiver.next() => {
                let message = match incoming {
                    Some(Ok(Message::Close(_))) | None => break None,
                    Some(Ok(message)) => message,
                    Some(Err(err)) => break oversized_close(id, &err),
                };
                let msg = match traffic.receive(id, message, time::current_tick(), Instant::now()) {
                    Ok(Some(msg)) => msg,
                    Ok(None) => continue,
                    Err(close) => break Some(close),
                };
                let _publishing = state.publication.lock().await;
                if !state.clients.lock().unwrap().get(&id).is_some_and(|client| client.conn == conn) {
                    break None;
                }
                if sequence == u32::MAX - 1 {
                    break None;
                }
                sequence += 1;
                let seq = named.map(|_| (u64::from(generation) << 32) | u64::from(sequence));
                handle_client_msg(&state, id, msg, seq).await
                    .and_then(|r| serde_json::to_vec(&r).ok()).map(Bytes::from)
            },
            Some(bytes) = snapshots.recv() => Some(bytes),
            update = broadcasts.recv() => match update {
                Ok(bytes) => Some(bytes),
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(id, skipped, "client lagging");
                    None
                }
                Err(broadcast::error::RecvError::Closed) => break None,
            },
            _ = check.tick() => {
                let _publishing = state.publication.lock().await;
                let present = state.clients.lock().unwrap().get(&id)
                    .filter(|c| c.conn == conn).map(|c| c.present);
                let Some(present) = present else { break None };
                missing_checks = if present { 0 } else { missing_checks + 1 };
                if missing_checks >= REJOIN_AFTER_CHECKS {
                    if let Some(owner) = named {
                        // A lost initial join is retried with the same encoded spawn.
                        if let Some(join) = &join {
                            bus::publish(&state.nats, JOINS.to_owned(), join).await;
                        }
                        bus::publish(&state.nats, SESSIONS.to_owned(), &SessionRequest {
                            account: player.account.to_string(), owner, change: SessionChange::Missing,
                        }).await;
                    } else if let Some(join) = join_request(&state.rules, state.gateway, &player, None) {
                        bus::publish(&state.nats, JOINS.to_owned(), &join).await;
                    }
                    missing_checks = 0;
                }
                None
            }
        };
        if let Some(bytes) = outgoing {
            stats::WS_OUT.add(bytes.len());
            if sender.send(Message::Binary(bytes)).await.is_err() {
                break None;
            }
        }
    };
    if let Some(close) = close {
        let _ = tokio::time::timeout(
            Duration::from_millis(250),
            sender.send(Message::Close(Some(close))),
        )
        .await;
    }

    stats::PLAYERS.fetch_sub(1, Ordering::Relaxed);
    let _publishing = state.publication.lock().await;
    let disconnected = {
        let mut clients = state.clients.lock().unwrap();
        clients
            .get(&id)
            .is_some_and(|c| c.conn == conn)
            .then(|| clients.remove(&id))
            .flatten()
    };
    let Some(client) = disconnected else { return };
    if let Some(owner) = named {
        send_player_envelope(&state, player_session(id, generation, arrival, false)).await;
        let until = time::world_ms().saturating_add(state.options.leave_after.as_millis() as u64);
        state
            .sessions
            .lock()
            .unwrap()
            .away(player.account.as_str(), owner, client.at, until);
        bus::publish(
            &state.nats,
            SESSIONS.to_owned(),
            &SessionRequest {
                account: player.account.to_string(),
                owner,
                change: SessionChange::Away {
                    until_ms: until,
                    x: client.at.0,
                    y: client.at.1,
                    z: client.at.2,
                },
            },
        )
        .await;
    } else {
        drop(_publishing);
        if state.drain.started.load(Ordering::SeqCst) {
            while state.sure.lock().unwrap().any_from(id) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        leave(&state.nats, &state.sure, id).await;
    }
}

async fn send_player_envelope(state: &AppState, mut env: worldmesh_core::protocol::Envelope) {
    let id = env.from.id;
    env.ack = Some(AckTo::Gateway(state.gateway));
    state
        .sure
        .lock()
        .unwrap()
        .track(&env, vec![Target::entity(id)], time::current_tick());
    bus::publish(&state.nats, entity_subject(id), &env).await;
}

/// Subscribe to `subject` while `wanted`, and drop the subscription (unsubscribing) when not.
async fn follow<T>(
    nats: &async_nats::Client,
    subject: &str,
    wanted: bool,
    feed: Option<mpsc::UnboundedReceiver<T>>,
) -> Option<mpsc::UnboundedReceiver<T>>
where
    T: serde::de::DeserializeOwned + Send + 'static,
{
    match (wanted, feed) {
        (true, None) => bus::subscribe::<T>(nats, subject).await.ok(),
        (true, feed) => feed,
        (false, _) => None,
    }
}

/// The next message on a subscription we may not have.
async fn next<T>(feed: &mut Option<mpsc::UnboundedReceiver<T>>) -> Option<T> {
    match feed {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// When an input for (`tick`, `sub`) should take effect. Groups have already simulated tick
/// `now`; `now + 1` is the earliest tick an input can still change. Tick 0 (or anything
/// already past) means "as soon as possible"; nothing is scheduled more than 5 s ahead.
fn schedule_input(tick: u64, sub: u8, now: u64) -> (u64, u8) {
    if tick <= now {
        (now + 1, 0)
    } else {
        (tick.min(now + time::ticks_in(MAX_INPUT_LEAD_MS)), sub)
    }
}

/// How early an input for (`tick`, `sub`) reached us. The change happens `sub` steps into
/// tick `tick`'s movement, which covers the time from tick - 1 to tick.
fn early_ms(tick: u64, sub: u8, substeps: u8, now_ms: u64) -> i64 {
    let tick_ms = time::tick_ms();
    let change_ms =
        tick.saturating_sub(1) * tick_ms + u64::from(sub) * tick_ms / u64::from(substeps.max(1));
    change_ms as i64 - now_ms as i64
}

/// Handle one message from a player; returns a reply for that player only, if any.
async fn handle_client_msg(
    state: &AppState,
    id: EntityId,
    msg: ClientMsg,
    seq: Option<u64>,
) -> Option<ServerMsg> {
    let envelope = |kind, traced| match seq {
        Some(seq) => from_player_sequence(id, kind, traced, seq),
        None => from_player(id, kind, traced),
    };
    match msg {
        ClientMsg::Input { tick, sub, input } => {
            let input = match state.rules.input_from_json(input) {
                Ok(bytes) => bytes,
                Err(err) => {
                    warn!(id, %err, "dropping an input the game doesn't understand");
                    return None;
                }
            };
            let substeps = state.config.input_substeps.max(1);
            let sub = sub.min(substeps - 1);
            let now_ms = time::world_ms();
            let (at_tick, at_sub) = schedule_input(tick, sub, now_ms / time::tick_ms());
            let mut env = envelope(
                Kind::Input {
                    at_tick,
                    sub: at_sub,
                    input,
                },
                false,
            );
            // Sure, but only the latest: it replaces any earlier input still unconfirmed.
            env.ack = Some(AckTo::Gateway(state.gateway));
            {
                let mut sure = state.sure.lock().unwrap();
                sure.retain(|e| !(e.to == env.to && matches!(e.kind, Kind::Input { .. })));
                sure.track(&env, vec![Target::entity(id)], time::current_tick());
            }
            bus::publish(&state.nats, entity_subject(id), &env).await;
            // Tick 0 ("as soon as possible") has no moment to be early for.
            let early = if tick == 0 {
                0
            } else {
                early_ms(tick, sub, substeps, now_ms)
            };
            Some(ServerMsg::InputAck {
                tick,
                sub,
                early_ms: early,
            })
        }
        ClientMsg::Command { name, command } => {
            // Addressed to the player's own entity: the bus delivers it to whichever group
            // simulates them now, and the world's handlers decide what it does.
            let (msg, body) = match state.rules.command_from_json(&name, command) {
                Ok(encoded) => encoded,
                Err(err) => {
                    warn!(id, %name, %err, "dropping a command the world doesn't understand");
                    return None;
                }
            };
            send_player_envelope(state, envelope(Kind::Command { msg, body }, true)).await;
            None
        }
        ClientMsg::Settings {
            compact,
            debug,
            stats,
        } => {
            if let Some(c) = state.clients.lock().unwrap().get_mut(&id) {
                if c.compact != compact {
                    c.encoder.reset(); // the next snapshot sends everyone in full
                }
                (c.compact, c.debug, c.stats) = (compact, debug, stats);
            }
            None
        }
        ClientMsg::Debug {
            set_groups,
            set_spatial,
            regroup,
            binary_bus,
            set_lag,
            set_loss,
        } => {
            if !state.options.allow_debug {
                warn!(id, "debug commands are turned off on this gateway");
                return None;
            }
            info!(
                id,
                ?set_groups,
                ?set_spatial,
                ?regroup,
                ?binary_bus,
                ?set_lag,
                ?set_loss,
                "debug command"
            );
            let cmd = DebugCommand {
                set_groups,
                set_spatial,
                regroup: regroup == Some(true),
                binary_bus,
                set_lag,
                set_loss,
            };
            bus::publish(&state.nats, DEBUG_COMMANDS.to_string(), &cmd).await;
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use serde_json::Value;
    use worldmesh_core::protocol::CellView;
    use worldmesh_sim::test_game::{self, Health, Hurt};

    fn entity(id: u32, x: f32, spatial: u32) -> ViewEntity {
        ViewEntity {
            id,
            x,
            y: 1.0,
            z: 0.0,
            group: 1,
            spatial,
            player: true,
            kind: 0,
            parts: Vec::new(),
        }
    }

    fn cell(
        spatial: u32,
        tick: u64,
        player: u32,
        entities: Vec<ViewEntity>,
        events: Vec<&[u8]>,
    ) -> SpatialViews {
        let events = events
            .into_iter()
            .map(|e| WireEvent {
                msg: 0,
                body: e.to_vec(),
            })
            .collect();
        SpatialViews {
            spatial,
            tick,
            views: vec![CellView {
                player,
                entities,
                events,
                senses: Vec::new(),
            }],
        }
    }

    #[test]
    fn a_view_merges_cells_keeping_the_newest_copy_of_each_entity() {
        let fresh = vec![
            cell(
                0x8001,
                100,
                7,
                vec![entity(1, 10.0, 0x8001), entity(2, 31.9, 0x8001)],
                vec![b"\xa1a"],
            ),
            cell(
                0x8002,
                101,
                7,
                vec![entity(2, 32.1, 0x8002), entity(3, 40.0, 0x8002)],
                vec![b"\xa1b"],
            ),
        ];
        let (entities, events, _) = merge_view(7, &fresh, &[0x8001, 0x8002].into());
        let got: Vec<(u32, f32)> = entities.iter().map(|e| (e.id, e.x)).collect();
        assert_eq!(
            got,
            vec![(1, 10.0), (2, 32.1), (3, 40.0)],
            "2 crossed over: the newer report wins"
        );
        assert_eq!(events.len(), 2);
        let (_, events, _) = merge_view(7, &fresh, &[0x8002].into());
        assert_eq!(
            events.len(),
            1,
            "a cell's events go out once, with its first update"
        );
        let (entities, _, _) = merge_view(8, &fresh, &BTreeSet::new());
        assert!(
            entities.is_empty(),
            "nothing for a player no cell sent a view for"
        );
    }

    #[test]
    fn json_snapshots_name_kinds_components_and_events() {
        let rules = test_game::rules();
        let health = rules.component_id::<Health>().unwrap();
        let mut e = entity(4, 2.0, 0x8001);
        e.parts = vec![(health, Bytes::from(codec::to_bytes(&Health(90)).unwrap()))];
        let event = WireEvent {
            msg: rules.message_id::<Hurt>().unwrap(),
            body: codec::to_bytes(&Hurt { id: 4, hp: 90 }).unwrap(),
        };
        let bytes = json_snapshot(&rules, 55, &[e], &[event], &[], &[], &[]);
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["t"], "snapshot");
        assert_eq!(v["entities"][0]["kind"], "unit");
        assert_eq!(v["entities"][0]["view"]["health"], 90);
        assert_eq!(v["events"][0]["name"], "hurt");
        assert_eq!(v["events"][0]["data"]["hp"], 90);
    }

    #[test]
    fn player_values_are_checked_against_the_worlds_types() {
        let rules = test_game::rules();
        let (msg, body) = rules
            .command_from_json("command", serde_json::json!({ "Hit": { "target": 2 } }))
            .unwrap();
        assert_eq!(rules.message(msg).unwrap().name, "command");
        assert!(matches!(
            codec::from_bytes::<test_game::Command>(&body),
            Some(test_game::Command::Hit { target: 2 })
        ));
        assert!(rules
            .command_from_json("command", serde_json::json!({ "Teleport": {} }))
            .is_err());
        assert!(
            rules
                .command_from_json("dance", serde_json::json!(null))
                .is_err(),
            "not a command"
        );
        assert!(
            rules
                .command_from_json("damage", serde_json::json!(5))
                .is_err(),
            "an action, not a command"
        );
        assert!(rules
            .input_from_json(serde_json::json!({ "dx": 1.0, "dy": 0.0 }))
            .is_ok());
        assert!(rules
            .input_from_json(serde_json::json!({ "dx": "east" }))
            .is_err());
    }

    #[test]
    fn a_join_uses_the_worlds_join_function() {
        let rules = test_game::rules();
        let player = Player::new(3, Account::new("ada"));
        let owner = SessionOwner {
            gateway: 1,
            since_ms: 5,
            connection: 9,
        };
        let join = join_request(&rules, 1, &player, Some(owner)).unwrap();
        assert_eq!(join.owner, Some(owner));
        assert_eq!(
            (join.id, join.x, join.y, rules.kind_name(join.kind)),
            (3, 10.5, 10.5, "unit")
        );
    }

    #[test]
    fn a_world_without_a_connect_function_lets_a_connection_in() {
        let rules = test_game::rules();
        let connect = connection(
            &HeaderMap::new(),
            BTreeMap::new(),
            "10.0.0.1:443".to_string(),
        );
        assert_eq!(connect.from.as_deref(), Some("10.0.0.1:443"));
        assert_eq!(rules.connect(&connect), Ok(Account::default()));
    }

    #[test]
    fn a_connection_carries_its_token_from_the_url_or_the_authorization_header() {
        let mut query = BTreeMap::new();
        query.insert("token".to_string(), "from-the-url".to_string());
        let in_url = connection(&HeaderMap::new(), query, "10.0.0.1:443".to_string());
        assert_eq!(in_url.token.as_deref(), Some("from-the-url"));
        assert_eq!(in_url.param("token"), Some("from-the-url"));

        let mut headers = HeaderMap::new();
        headers.insert("Authorization", "Bearer from-the-header".parse().unwrap());
        let in_header = connection(&headers, BTreeMap::new(), "10.0.0.1:443".to_string());
        assert_eq!(in_header.token.as_deref(), Some("from-the-header"));
        assert_eq!(
            in_header.header("authorization"),
            Some("Bearer from-the-header")
        );

        let mut headers = HeaderMap::new();
        headers.insert("Authorization", "Basic abc".parse().unwrap());
        let other_scheme = connection(&headers, BTreeMap::new(), "10.0.0.1:443".to_string());
        assert_eq!(other_scheme.token, None, "only bearer tokens");
    }

    #[test]
    fn inputs_are_scheduled_no_earlier_than_the_next_tick_and_not_far_ahead() {
        worldmesh_core::time::set_tick_hz(10);
        assert_eq!(schedule_input(0, 5, 1000), (1001, 0), "as soon as possible");
        assert_eq!(
            schedule_input(999, 5, 1000),
            (1001, 0),
            "too late for its tick"
        );
        assert_eq!(schedule_input(1003, 5, 1000), (1003, 5));
        assert_eq!(
            schedule_input(9999, 5, 1000),
            (1050, 5),
            "at most 5 s ahead"
        );
        // Tick 1001's movement covers 100.0 s to 100.1 s; sub 8 of 16 is 100.05 s.
        assert_eq!(early_ms(1001, 8, 16, 100_000), 50);
        assert_eq!(early_ms(1001, 0, 16, 100_020), -20);
    }
}
