//! One binary, four roles. A game's `main` hands its [`World`] to [`run`], and the same binary
//! then runs as whichever process the command line asks for:
//!
//! ```text
//! my-game orchestrator --groups 2 --spatial 2
//! my-game group
//! my-game spatial
//! my-game gateway --listen 0.0.0.0:8080
//! ```
//!
//! Every option can also come from an environment variable (shown in `--help`), which suits
//! containers: run any number of identical `group` or `spatial` containers and they pick their
//! own ids. Options before the role (`--nats-url`, `--tick-hz`, `--store`, `--save-every-ms`)
//! are the same for every process in a world.

use std::fmt;
use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

pub use crate::nats::NatsOptions;
use crate::observability::Observability;
use worldmesh_core::protocol::GroupId;
use worldmesh_core::time;
use worldmesh_gateway::{GatewayLimits, GatewayOptions};
use worldmesh_sim::group;
use worldmesh_sim::world::World;
use {
    worldmesh_gateway as gateway, worldmesh_orchestrator as orchestrator,
    worldmesh_spatial as spatial,
};

/// The command line every Worldmesh process takes.
#[derive(Clone, Parser)]
#[command(about = "A Worldmesh world process")]
pub struct Cli {
    /// NATS bus address. For a NATS cluster, list several, separated by commas: the process
    /// connects to one of them at random (spreading processes over the cluster), and moves to
    /// another if its server stops.
    #[arg(long, env = "NATS_URL", default_value = "nats://127.0.0.1:4222", hide_env_values = true)]
    pub nats_url: String,

    #[command(flatten)]
    pub nats: NatsOptions,

    /// Private HTTP listener for /health, /ready, and /metrics.
    #[arg(long, env = "OBSERVABILITY_LISTEN", default_value = "127.0.0.1:0")]
    pub observability_listen: SocketAddr,

    /// Simulation ticks per second. Every process in the world must use the same value.
    #[arg(long, env = "TICK_HZ", default_value_t = time::DEFAULT_TICK_HZ)]
    pub tick_hz: u32,

    /// Where saved entities are kept: `postgres://user:password@host/database`. Group processes
    /// write to it, and the orchestrator brings saved entities back from it when the world
    /// starts; other roles ignore it. Without it, nothing is saved.
    #[arg(long, env = "STORE_URL")]
    pub store: Option<String>,

    /// How often each saved entity is checked, and written if it changed, in ms. New entities
    /// and removals are written right away.
    #[arg(long, env = "SAVE_EVERY_MS", default_value_t = 10_000)]
    pub save_every_ms: u64,

    #[command(subcommand)]
    pub role: Role,
}

impl fmt::Debug for Cli {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cli")
            .field("nats", &self.nats)
            .field("observability_listen", &self.observability_listen)
            .field("tick_hz", &self.tick_hz)
            .field("store", &self.store.as_ref().map(|_| "[redacted]"))
            .field("save_every_ms", &self.save_every_ms)
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

/// Which process to run.
#[derive(Debug, Clone, Subcommand)]
pub enum Role {
    /// Run Server Entity Groups: simulate the entities the orchestrator gives them (the only
    /// role that runs the game's simulation).
    Group {
        /// Id of the first group this process runs; by default it picks a random one.
        #[arg(long, env = "GROUP_ID")]
        group_id: Option<GroupId>,
    },
    /// Run a Spatial Layer Cell: tracks every entity in the chunks it's given, builds players'
    /// views of them, routes area actions and answers spatial queries.
    Spatial {
        /// Fixed id; by default each process picks a random one.
        #[arg(long, env = "SPATIAL_ID")]
        spatial_id: Option<GroupId>,
    },
    /// Run a gateway: holds player WebSockets and puts each player's view together.
    Gateway {
        #[arg(long, env = "LISTEN", default_value = "0.0.0.0:8080")]
        listen: String,
        /// NATS monitoring endpoint (host:port) to include NATS in the debug graphs.
        #[arg(long, env = "NATS_MONITOR")]
        nats_monitor: Option<String>,
        /// Accept debug panel commands (scaling, fake lag, fake loss) from players. Development
        /// only.
        #[arg(long, env = "ALLOW_DEBUG")]
        allow_debug: bool,
        /// How long a player's entity stays in the world after their connection drops, for
        /// them to come back to. Only for worlds whose connect function names an account:
        /// without one, players leave as soon as their socket closes.
        #[arg(long, env = "LEAVE_AFTER_MS", default_value = "30000")]
        leave_after_ms: u64,
        /// Maximum inbound WebSocket frame and reassembled message size in bytes.
        #[arg(long, env = "MAX_WS_MESSAGE_BYTES", default_value_t = GatewayLimits::DEFAULT.max_message_bytes)]
        max_ws_message_bytes: NonZeroUsize,
        /// Inputs admitted per socket per server tick.
        #[arg(long, env = "MAX_INPUTS_PER_TICK", default_value_t = GatewayLimits::DEFAULT.max_inputs_per_tick)]
        max_inputs_per_tick: NonZeroU32,
        /// Game commands admitted per socket in a rolling second.
        #[arg(long, env = "MAX_COMMANDS_PER_SECOND", default_value_t = GatewayLimits::DEFAULT.max_commands_per_second)]
        max_commands_per_second: NonZeroU32,
        /// All inbound WebSocket messages admitted per socket in a rolling second.
        #[arg(long, env = "MAX_WS_MESSAGES_PER_SECOND", default_value_t = GatewayLimits::DEFAULT.max_messages_per_second)]
        max_ws_messages_per_second: NonZeroU32,
    },
    /// Run the orchestrator: picks the groups and Spatial Layer Cells in use and places entities.
    Orchestrator {
        /// How many Server Entity Groups to use (more are started on group processes as needed).
        #[arg(long, env = "GROUPS", default_value_t = 2)]
        groups: u32,
        /// How many Spatial Layer Cells to use (capped at how many are running).
        #[arg(long, env = "SPATIAL", default_value_t = 2)]
        spatial: u32,
    },
}

/// Run the process the command line asks for, with this world. Sets up logging (`RUST_LOG`,
/// default `info`) unless the program already has a tracing subscriber.
pub async fn run(world: World) -> Result<()> {
    run_with(world, Cli::parse()).await
}

/// Like [`run`], with a command line you parsed yourself (say, as part of a bigger CLI).
pub async fn run_with(world: World, cli: Cli) -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init();

    let tick_ms = time::set_tick_hz(cli.tick_hz);
    info!(tick_hz = cli.tick_hz, tick_ms, "tick rate");
    worldmesh_core::stats::READINESS.reset();
    let role = match &cli.role {
        Role::Group { .. } => "group-host",
        Role::Spatial { .. } => "spatial",
        Role::Gateway { .. } => "gateway",
        Role::Orchestrator { .. } => "orchestrator",
    };
    let observability = Observability::start(cli.observability_listen, role).await?;
    let nats = cli.nats.connect(&cli.nats_url).await?;
    observability.track_bus(&nats);
    // Checked (and frozen) the same way in every role, so a mistake shows up everywhere.
    let rules = world.build();
    let config = rules.config;

    // Only groups (writing) and the orchestrator (loading) use the store.
    let store = match (&cli.role, &cli.store) {
        (Role::Group { .. } | Role::Orchestrator { .. }, Some(url)) => {
            if !rules.saves_anything() {
                warn!("--store is set, but no kind is saved: mark kinds with world.saved(kind)");
            }
            Some(open_store_with_retry(url).await?)
        }
        _ => None,
    };

    match cli.role {
        Role::Group { group_id } => {
            let saving = store.map(|store| group::Saving {
                saver: worldmesh_store::Saver::spawn(store.clone()),
                store,
                every: Duration::from_millis(cli.save_every_ms.max(1)),
            });
            group::run(nats, rules, group_id, saving).await
        }
        Role::Spatial { spatial_id } => spatial::run(nats, config, spatial_id).await,
        Role::Gateway {
            listen,
            nats_monitor,
            allow_debug,
            leave_after_ms,
            max_ws_message_bytes,
            max_inputs_per_tick,
            max_commands_per_second,
            max_ws_messages_per_second,
        } => {
            gateway::run_with_limits(
                nats,
                rules,
                GatewayOptions {
                    listen,
                    nats_monitor,
                    allow_debug,
                    leave_after: Duration::from_millis(leave_after_ms),
                },
                GatewayLimits {
                    max_message_bytes: max_ws_message_bytes,
                    max_inputs_per_tick,
                    max_commands_per_second,
                    max_messages_per_second: max_ws_messages_per_second,
                },
            )
            .await
        }
        Role::Orchestrator { groups, spatial } => {
            orchestrator::run(nats, config, groups, spatial, store).await
        }
    }
}

/// Open the store, retrying every second while it can't be reached (it may still be starting).
/// A URL it doesn't understand is an error straight away.
async fn open_store_with_retry(url: &str) -> Result<Arc<dyn worldmesh_store::Store>> {
    // Groups and the orchestrator are separate processes, so they need a store they share: an
    // in-memory one would give each its own.
    let known = ["postgres://", "postgresql://"];
    if !known.iter().any(|k| url.trim().starts_with(k)) {
        anyhow::bail!("--store {url:?}: use postgres://user:password@host/database");
    }
    let mut tries = 0u32;
    loop {
        match worldmesh_store::open(url).await {
            Ok(store) => {
                info!(store = store.describe(), "saving to the store");
                return Ok(store);
            }
            Err(err) => {
                if tries.is_multiple_of(10) {
                    warn!(
                        err = format!("{err:#}"),
                        "can't reach the store yet: retrying"
                    );
                }
                tries += 1;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// Connect to NATS, retrying every second: the bus may still be starting (docker compose
/// doesn't wait for readiness). `url` may list several servers of a cluster, separated by
/// commas. List each failover address when using TLS.
pub async fn connect_with_retry(url: &str) -> async_nats::Client {
    loop {
        match NatsOptions::default().connect(url).await {
            Ok(client) => return client,
            Err(err) => {
                warn!(%err, "invalid NATS configuration, retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_parses_every_role() {
        let cli = Cli::try_parse_from(["game", "--tick-hz", "20", "orchestrator", "--groups", "3"])
            .unwrap();
        assert_eq!(cli.tick_hz, 20);
        assert!(matches!(
            cli.role,
            Role::Orchestrator {
                groups: 3,
                spatial: 2
            }
        ));
        let cli = Cli::try_parse_from(["game", "gateway", "--allow-debug"]).unwrap();
        assert!(matches!(
            cli.role,
            Role::Gateway {
                allow_debug: true,
                ..
            }
        ));
        assert!(Cli::try_parse_from(["game", "group", "--group-id", "7"]).is_ok());
        assert!(Cli::try_parse_from(["game", "spatial"]).is_ok());
        assert!(Cli::try_parse_from(["game"]).is_err(), "a role is required");
    }

    #[test]
    fn gateway_limits_accept_positive_overrides() {
        let cli = Cli::try_parse_from([
            "game",
            "gateway",
            "--max-ws-message-bytes",
            "2048",
            "--max-inputs-per-tick",
            "4",
            "--max-commands-per-second",
            "20",
            "--max-ws-messages-per-second",
            "100",
        ])
        .unwrap();
        assert!(matches!(
            cli.role,
            Role::Gateway {
                max_ws_message_bytes,
                max_inputs_per_tick,
                max_commands_per_second,
                max_ws_messages_per_second,
                ..
            } if max_ws_message_bytes.get() == 2048
                && max_inputs_per_tick.get() == 4
                && max_commands_per_second.get() == 20
                && max_ws_messages_per_second.get() == 100
        ));
        assert!(Cli::try_parse_from(["game", "gateway", "--max-inputs-per-tick", "0"]).is_err());
    }

    #[test]
    fn a_nats_address_can_list_a_clusters_servers() {
        assert_eq!(
            crate::nats::parse_servers("nats://127.0.0.1:4222")
                .unwrap()
                .len(),
            1
        );
        let servers =
            crate::nats::parse_servers("nats://a:4222, nats://b:4222,nats://c:4222").unwrap();
        let hosts: Vec<&str> = servers.iter().map(|s| s.host()).collect();
        assert_eq!(hosts, vec!["a", "b", "c"]);
    }

    #[test]
    fn nats_cli_requires_complete_credentials_and_keeps_passwords_out_of_debug() {
        let cli = Cli::try_parse_from([
            "game",
            "--nats-user",
            "example",
            "--nats-password",
            "example-test-password",
            "--nats-require-tls",
            "--nats-ca-file",
            "ca.pem",
            "gateway",
        ])
        .unwrap();
        assert!(cli.nats.nats_require_tls);
        assert_eq!(
            cli.nats.nats_ca_file.as_deref(),
            Some(std::path::Path::new("ca.pem"))
        );
        assert!(!format!("{cli:?}").contains("example-test-password"));
        assert!(Cli::try_parse_from(["game", "--nats-user", "example", "gateway"]).is_err());
        assert!(Cli::try_parse_from([
            "game",
            "--nats-user",
            "example",
            "--nats-password",
            "password",
            "--nats-credentials-file",
            "user.creds",
            "gateway",
        ])
        .is_err());
    }
}
