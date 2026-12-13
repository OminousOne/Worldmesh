use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use async_nats::{Client, ConnectOptions, Event, ServerAddr};
use clap::Args;
use tracing::{info, warn};

/// Authentication and TLS settings shared by all Worldmesh roles.
#[derive(Args, Clone, Default)]
pub struct NatsOptions {
    /// NATS username. Set a different one for each Worldmesh role.
    #[arg(long = "nats-user", env = "NATS_USER", requires = "nats_password")]
    pub nats_user: Option<String>,
    /// NATS password. Supply it through the environment in production.
    #[arg(
        long = "nats-password",
        env = "NATS_PASSWORD",
        requires = "nats_user",
        hide_env_values = true
    )]
    pub nats_password: Option<String>,
    /// NATS user JWT and NKey seed in a .creds file.
    #[arg(
        long = "nats-credentials-file",
        env = "NATS_CREDENTIALS_FILE",
        conflicts_with_all = ["nats_user", "nats_password"]
    )]
    pub nats_credentials_file: Option<PathBuf>,
    /// Require TLS on every NATS connection, including cluster reconnects.
    #[arg(long = "nats-require-tls", env = "NATS_REQUIRE_TLS")]
    pub nats_require_tls: bool,
    /// Additional trusted CA certificates in a PEM file. Implies TLS.
    #[arg(long = "nats-ca-file", env = "NATS_CA_FILE")]
    pub nats_ca_file: Option<PathBuf>,
}

impl fmt::Debug for NatsOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NatsOptions")
            .field("nats_user", &self.nats_user)
            .field(
                "nats_password",
                &self.nats_password.as_ref().map(|_| "[redacted]"),
            )
            .field("nats_credentials_file", &self.nats_credentials_file)
            .field("nats_require_tls", &self.nats_require_tls)
            .field("nats_ca_file", &self.nats_ca_file)
            .finish()
    }
}

impl NatsOptions {
    async fn prepare(&self, addresses: &str) -> Result<(ConnectOptions, Vec<ServerAddr>)> {
        let servers = parse_servers(addresses)?;
        ensure!(
            self.nats_user.is_some() == self.nats_password.is_some(),
            "NATS_USER and NATS_PASSWORD must be supplied together"
        );
        ensure!(
            self.nats_credentials_file.is_none() || self.nats_user.is_none(),
            "choose either NATS_CREDENTIALS_FILE or NATS_USER and NATS_PASSWORD"
        );
        let tls = self.nats_require_tls
            || self.nats_ca_file.is_some()
            || servers
                .iter()
                .any(|server| matches!(server.scheme(), "tls" | "wss"));
        ensure!(
            !tls || servers.iter().all(|server| server.scheme() != "ws"),
            "NATS requires TLS, so use wss:// for WebSocket addresses"
        );

        let mut options =
            ConnectOptions::new()
                .require_tls(tls)
                .event_callback(|event| async move {
                    if let Event::ServerError(err) = event {
                        warn!(%err, "NATS reported a server error");
                    }
                });
        if tls {
            // NATS can send its server list in the INFO read before the TLS handshake.
            // Keep authenticated reconnects scoped to the addresses the operator supplied.
            options = options.ignore_discovered_servers();
        }
        if let Some(path) = &self.nats_ca_file {
            tokio::fs::File::open(path)
                .await
                .with_context(|| format!("opening NATS CA file {}", path.display()))?;
            options = options.add_root_certificates(path.clone());
        }
        if let (Some(user), Some(password)) = (&self.nats_user, &self.nats_password) {
            options = options.user_and_password(user.clone(), password.clone());
        }
        if let Some(path) = &self.nats_credentials_file {
            options = options
                .credentials_file(path)
                .await
                .context("loading NATS credentials")?;
        }
        Ok((options, servers))
    }

    /// Validate the connection settings and retry while NATS starts.
    pub async fn connect(&self, addresses: &str) -> Result<Client> {
        let (options, servers) = self.prepare(addresses).await?;
        loop {
            match options.clone().connect(servers.clone()).await {
                Ok(client) => {
                    info!("connected to NATS");
                    return Ok(client);
                }
                Err(err) => {
                    warn!(%err, "NATS connection failed, retrying");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

pub(crate) fn parse_servers(addresses: &str) -> Result<Vec<ServerAddr>> {
    let servers: Vec<ServerAddr> = addresses
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .enumerate()
        .map(|(i, address)| {
            let server: ServerAddr = address.parse().map_err(|_| {
                anyhow::anyhow!("invalid NATS server address at position {}", i + 1)
            })?;
            ensure!(
                !server.host().is_empty(),
                "NATS server address {} needs a host",
                i + 1
            );
            ensure!(
                server.username().is_none() && server.password().is_none(),
                "supply NATS credentials separately from NATS_URL"
            );
            Ok(server)
        })
        .collect::<Result<_>>()?;
    ensure!(
        !servers.is_empty(),
        "NATS_URL needs at least one server address"
    );
    ensure!(
        servers
            .iter()
            .all(|server| server.is_websocket() == servers[0].is_websocket()),
        "use one transport for all NATS server addresses"
    );
    Ok(servers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_tls_server_list_rejects_a_plain_websocket_address() {
        let err = NatsOptions::default()
            .prepare("wss://local-one:443,ws://local-two:80")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("use wss://"));
    }

    #[tokio::test]
    async fn configured_credentials_are_checked_before_attempting_a_connection() {
        let username_only = NatsOptions {
            nats_user: Some("example".into()),
            ..Default::default()
        };
        assert!(username_only
            .prepare("localhost")
            .await
            .unwrap_err()
            .to_string()
            .contains("must be supplied together"));

        let missing_file = NatsOptions {
            nats_credentials_file: Some(std::env::current_exe().unwrap().join("user.creds")),
            ..Default::default()
        };
        assert!(missing_file
            .prepare("localhost")
            .await
            .unwrap_err()
            .to_string()
            .contains("loading NATS credentials"));
    }

    #[test]
    fn an_address_with_inline_credentials_is_rejected_without_echoing_it() {
        let err = parse_servers("tls://example:demo-password@localhost:4222").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("supply NATS credentials separately"));
        assert!(!message.contains("demo-password"));
    }

    /// Use a disposable server running examples/nats/secure.conf with a private test CA.
    #[tokio::test]
    async fn the_secure_nats_policy_enforces_each_roles_subject_permissions() {
        let Ok(url) = std::env::var("WORLDMESH_TEST_NATS_URL") else {
            eprintln!("skipped: set WORLDMESH_TEST_NATS_URL to the secured NATS fixture");
            return;
        };
        let ca = PathBuf::from(
            std::env::var_os("WORLDMESH_TEST_NATS_CA_FILE").expect("private fixture CA file"),
        );
        let roles = [
            (
                "gateway",
                "control.leaves",
                "gateway.1.views",
                "control.groups",
                "control.heartbeat",
            ),
            (
                "group",
                "control.heartbeat",
                "control.assignments",
                "control.spatial_heartbeat",
                "control.sessions.1",
            ),
            (
                "spatial",
                "control.spatial_heartbeat",
                "spatial.32769.reports",
                "group.all.inbox",
                "entity.7",
            ),
            (
                "orchestrator",
                "control.assignments",
                "control.player_ids",
                "entity.7",
                "gateway.1.views",
            ),
        ];
        for (role, publish, subscribe, forbidden_publish, forbidden_subscribe) in roles {
            let password_env = format!("WORLDMESH_NATS_{}_PASSWORD", role.to_ascii_uppercase());
            let login = NatsOptions {
                nats_user: Some(format!("worldmesh-{role}")),
                nats_password: Some(std::env::var(&password_env).expect(&password_env)),
                nats_ca_file: Some(ca.clone()),
                ..Default::default()
            };
            let (options, servers) = login.prepare(&url).await.unwrap();
            let (tx, mut errors) = tokio::sync::mpsc::unbounded_channel();
            let client = options
                .event_callback(move |event| {
                    let tx = tx.clone();
                    async move {
                        if let Event::ServerError(err) = event {
                            let _ = tx.send(err.to_string());
                        }
                    }
                })
                .connect(servers.clone())
                .await
                .unwrap();
            let wire = worldmesh_core::bus::wire_subject;
            let _probes = client.subscribe("worldmesh.protocol.*").await.unwrap();
            let _legacy = client.subscribe("control.stats").await.unwrap();
            client
                .publish(format!("worldmesh.protocol.{role}"), Default::default())
                .await
                .unwrap();
            let (publish, subscribe) = (wire(publish), wire(subscribe));
            let (forbidden_publish, forbidden_subscribe) =
                (wire(forbidden_publish), wire(forbidden_subscribe));
            let _allowed = client.subscribe(subscribe).await.unwrap();
            client.publish(publish, Default::default()).await.unwrap();
            let _denied = client.subscribe(forbidden_subscribe.clone()).await.unwrap();
            client
                .publish(forbidden_publish.clone(), Default::default())
                .await
                .unwrap();
            client.flush().await.unwrap();
            for subject in [forbidden_subscribe, forbidden_publish] {
                let error = tokio::time::timeout(Duration::from_secs(3), errors.recv())
                    .await
                    .unwrap_or_else(|_| panic!("{role}: no denial for {subject}"))
                    .unwrap();
                assert!(
                    error.contains("Permissions Violation") && error.contains(&subject),
                    "{role}: {error}"
                );
            }

            if role == "gateway" {
                let anonymous = ConnectOptions::new()
                    .require_tls(true)
                    .add_root_certificates(ca.clone());
                let failure = anonymous.connect(servers.clone()).await.unwrap_err();
                assert_eq!(
                    failure.kind(),
                    async_nats::ConnectErrorKind::AuthorizationViolation,
                );

                let untrusted = ConnectOptions::new()
                    .require_tls(true)
                    .user_and_password(login.nats_user.unwrap(), login.nats_password.unwrap());
                let failure = untrusted.connect(servers).await.unwrap_err();
                assert!(
                    failure.to_string().contains("UnknownIssuer"),
                    "expected the private CA to be rejected without its root: {failure}"
                );
            }
        }
    }
}
