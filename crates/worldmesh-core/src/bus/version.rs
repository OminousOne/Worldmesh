use std::future::Future;
use std::time::Duration;

use anyhow::{Context, Result};
use async_nats::{Client, Message};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::time::{self, Instant, MissedTickBehavior};
use tracing::{info, warn};

/// The wire version of the Worldmesh bus. Bump this for incompatible changes.
pub const PROTOCOL_VERSION: u32 = 1;

/// Turn a logical subject from [`crate::subjects`] into its published NATS subject.
pub fn wire_subject(subject: &str) -> String {
    format!("worldmesh.v{PROTOCOL_VERSION}.{subject}")
}

const ANNOUNCEMENTS: &str = "worldmesh.protocol.*";
// Every unversioned role reports stats here, including an idle orchestrator.
const LEGACY_STATS: &str = "control.stats";
const PROBE_EVERY: Duration = Duration::from_millis(400);
const STARTUP_CHECK: Duration = Duration::from_millis(1400);
const WARN_EVERY: Duration = Duration::from_secs(10);

/// The process announcing its protocol version.
#[derive(Debug, Clone, Copy)]
pub enum ProtocolRole {
    Orchestrator,
    Group,
    Spatial,
    Gateway,
}

impl ProtocolRole {
    fn subject(self) -> &'static str {
        match self {
            Self::Orchestrator => "worldmesh.protocol.orchestrator",
            Self::Group => "worldmesh.protocol.group",
            Self::Spatial => "worldmesh.protocol.spatial",
            Self::Gateway => "worldmesh.protocol.gateway",
        }
    }
}

// Keep this JSON shape readable across bus versions, including unknown added fields.
#[derive(Debug, Serialize, Deserialize)]
struct Announcement {
    version: u32,
    #[serde(default)]
    probe: bool,
}

fn incompatible(message: &Message, local: u32) -> Option<Announcement> {
    let peer: Announcement = serde_json::from_slice(&message.payload).ok()?;
    (peer.version != local).then_some(peer)
}

async fn announce(nats: &Client, role: ProtocolRole, version: u32, probe: bool) -> Result<()> {
    let announcement = serde_json::to_vec(&Announcement { version, probe })?;
    nats.publish(role.subject(), announcement.into())
        .await
        .context("announcing the Worldmesh bus protocol")
}

/// Check peer versions before starting a role and answer incompatible startup probes while it runs.
/// The versioned subject namespace keeps incompatible payloads out of the running role.
pub async fn with_protocol<T>(
    nats: &Client,
    role: ProtocolRole,
    run: impl Future<Output = Result<T>>,
) -> Result<T> {
    with_version(nats, role, PROTOCOL_VERSION, run).await
}

async fn with_version<T>(
    nats: &Client,
    role: ProtocolRole,
    version: u32,
    run: impl Future<Output = Result<T>>,
) -> Result<T> {
    let mut peers = nats.subscribe(ANNOUNCEMENTS).await?;
    let mut legacy = nats.subscribe(LEGACY_STATS).await?;
    nats.flush().await?;

    let deadline = time::sleep(STARTUP_CHECK);
    tokio::pin!(deadline);
    let mut probes = time::interval(PROBE_EVERY);
    probes.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            message = peers.next() => {
                let message = message.context("NATS protocol subscription closed during startup")?;
                let Some(peer) = incompatible(&message, version) else { continue };
                if peer.probe {
                    // A concurrently starting peer may have subscribed after our first probe.
                    let _ = time::timeout(PROBE_EVERY, async {
                        announce(nats, role, version, false).await?;
                        nats.flush().await?;
                        Ok::<(), anyhow::Error>(())
                    }).await;
                }
                anyhow::bail!(
                    "incompatible Worldmesh bus protocol for {role:?}: {} announced version {}, local version is {version}",
                    message.subject, peer.version,
                );
            }
            message = legacy.next() => {
                message.context("NATS legacy-bus subscription closed during startup")?;
                anyhow::bail!(
                    "incompatible Worldmesh bus protocol for {role:?}: found an unversioned process on {LEGACY_STATS}, local version is {version}",
                );
            }
            _ = &mut deadline => break,
            _ = probes.tick() => announce(nats, role, version, true).await?,
        }
    }

    info!(
        ?role,
        protocol_version = version,
        "Worldmesh bus protocol ready"
    );
    tokio::select! {
        result = run => result,
        result = watch(nats, role, version, peers, legacy) => result,
    }
}

async fn watch<T>(
    nats: &Client,
    role: ProtocolRole,
    version: u32,
    mut peers: async_nats::Subscriber,
    mut legacy: async_nats::Subscriber,
) -> Result<T> {
    let mut last_reply: Option<Instant> = None;
    let mut last_warning: Option<Instant> = None;
    loop {
        let (subject, remote) = tokio::select! {
            message = peers.next() => {
                let message = message.context("NATS protocol subscription closed")?;
                let Some(peer) = incompatible(&message, version) else { continue };
                if peer.probe && last_reply.is_none_or(|at| at.elapsed() >= PROBE_EVERY) {
                    if let Err(err) = announce(nats, role, version, false).await {
                        warn!(%err, "could not answer NATS protocol probe");
                    }
                    last_reply = Some(Instant::now());
                }
                (message.subject, Some(peer.version))
            }
            message = legacy.next() => {
                let message = message.context("NATS legacy-bus subscription closed")?;
                (message.subject, None)
            }
        };
        if last_warning.is_none_or(|at| at.elapsed() >= WARN_EVERY) {
            match remote {
                Some(peer_protocol) => warn!(
                    ?role, %subject, local_protocol = version, peer_protocol,
                    "ignoring a process with an incompatible Worldmesh bus protocol",
                ),
                None => warn!(
                    ?role, %subject, local_protocol = version,
                    "ignoring an unversioned Worldmesh process",
                ),
            }
            last_warning = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    static STARTUP_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn bus_messages_and_startup_probes_use_separate_namespaces() {
        assert_eq!(
            wire_subject(crate::subjects::ASSIGNMENTS),
            format!("worldmesh.v{PROTOCOL_VERSION}.control.assignments"),
        );
        assert_eq!(
            ProtocolRole::Gateway.subject(),
            "worldmesh.protocol.gateway"
        );
    }

    #[tokio::test]
    async fn compatible_peers_start_and_incompatible_peers_stay_out_of_the_running_world() {
        let Ok(url) = std::env::var("WORLDMESH_TEST_PROTOCOL_NATS") else {
            eprintln!("skipped: set WORLDMESH_TEST_PROTOCOL_NATS to a disposable NATS server");
            return;
        };
        let _guard = STARTUP_TESTS.lock().await;
        let client = async_nats::connect(&url).await.unwrap();
        let (ready, started) = oneshot::channel();
        let (stop, shutdown) = oneshot::channel();
        let active = tokio::spawn(async move {
            with_protocol(&client, ProtocolRole::Orchestrator, async {
                ready.send(()).unwrap();
                shutdown.await?;
                Ok(())
            })
            .await
        });
        time::timeout(Duration::from_secs(4), started)
            .await
            .unwrap()
            .unwrap();

        let peer = async_nats::connect(&url).await.unwrap();
        let wrong: Result<()> =
            with_version(&peer, ProtocolRole::Gateway, PROTOCOL_VERSION + 1, async {
                panic!("incompatible gateway entered its role")
            })
            .await;
        let message = wrong.unwrap_err().to_string();
        assert!(
            message.contains("incompatible Worldmesh bus protocol"),
            "{message}"
        );
        assert!(
            message.contains(&format!("announced version {PROTOCOL_VERSION},")),
            "{message}"
        );
        assert!(
            !active.is_finished(),
            "an incompatible startup stopped the running world"
        );

        with_protocol(&peer, ProtocolRole::Group, async { Ok(()) })
            .await
            .unwrap();
        stop.send(()).unwrap();
        active.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn the_bus_keeps_unversioned_and_incompatible_payloads_out_of_the_decoder() {
        let Ok(url) = std::env::var("WORLDMESH_TEST_PROTOCOL_NATS") else {
            eprintln!("skipped: set WORLDMESH_TEST_PROTOCOL_NATS to a disposable NATS server");
            return;
        };
        let client = async_nats::connect(&url).await.unwrap();
        let subject = "control.test_version_isolation";
        let mut current = crate::bus::subscribe::<[u32; 1]>(&client, subject)
            .await
            .unwrap();
        let mut old = client.subscribe(subject).await.unwrap();
        client.flush().await.unwrap();

        crate::bus::publish(&client, subject.to_owned(), &[1u32]).await;
        assert_eq!(
            time::timeout(Duration::from_secs(2), current.recv())
                .await
                .unwrap(),
            Some([1])
        );
        assert!(time::timeout(Duration::from_millis(100), old.next())
            .await
            .is_err());

        client
            .publish(subject, bytes::Bytes::from_static(b"[2]"))
            .await
            .unwrap();
        client
            .publish(
                format!("worldmesh.v{}.{subject}", PROTOCOL_VERSION + 1),
                bytes::Bytes::from_static(b"[3]"),
            )
            .await
            .unwrap();
        crate::bus::publish(&client, subject.to_owned(), &[4u32]).await;
        assert_eq!(
            time::timeout(Duration::from_secs(2), current.recv())
                .await
                .unwrap(),
            Some([4])
        );
    }

    #[tokio::test]
    async fn a_current_role_stops_at_startup_when_it_hears_an_unversioned_process() {
        let Ok(url) = std::env::var("WORLDMESH_TEST_PROTOCOL_NATS") else {
            eprintln!("skipped: set WORLDMESH_TEST_PROTOCOL_NATS to a disposable NATS server");
            return;
        };
        let _guard = STARTUP_TESTS.lock().await;
        let client = async_nats::connect(&url).await.unwrap();
        let old = async_nats::connect(&url).await.unwrap();
        let mut probes = old
            .subscribe(ProtocolRole::Spatial.subject())
            .await
            .unwrap();
        old.flush().await.unwrap();
        let send_legacy_stats = async {
            time::timeout(Duration::from_secs(2), probes.next())
                .await
                .unwrap()
                .unwrap();
            old.publish(LEGACY_STATS, bytes::Bytes::from_static(b"{}"))
                .await
                .unwrap();
        };
        let joining = with_protocol::<()>(&client, ProtocolRole::Spatial, async {
            panic!("spatial role started on the unversioned bus")
        });
        let (result, ()) = tokio::join!(joining, send_legacy_stats);
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("found an unversioned process"));
    }
}
