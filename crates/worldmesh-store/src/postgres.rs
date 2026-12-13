//! Postgres stores entity checkpoints, the latest checkpoint for each named character,
//! transaction decisions and orchestrator state. It creates the tables on first connect.
//! Use one database (or schema) per world.
//!
//! TLS follows the URL's `sslmode`: `prefer` (the default) uses TLS when the server offers it,
//! `require` insists, `disable` never does. Certificates are checked against the system's
//! trusted roots.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::sync::{Mutex, MutexGuard};
use tokio_postgres::config::Host;
use tokio_postgres::{Client, Config, GenericClient};
use tokio_postgres_rustls::MakeRustlsConnect;
use tracing::{info, warn};

use crate::transactions::{Decision, Exchange, Transaction};
use crate::{
    BoxFuture, Change, Character, Checkpoint, ControlLease, EntityId, EntityLocation, SavedEntity,
    Store,
};

// Every group can open the same empty database at startup.
const SCHEMA: &str = "
BEGIN;
SELECT pg_advisory_xact_lock(hashtext('worldmesh schema'));
CREATE TABLE IF NOT EXISTS worldmesh_entities (
    id         bigint PRIMARY KEY,
    kind       text NOT NULL,
    x          real NOT NULL,
    y          real NOT NULL,
    tick       bigint NOT NULL,
    components jsonb,
    saved_at   timestamptz NOT NULL DEFAULT now()
);
ALTER TABLE worldmesh_entities ADD COLUMN IF NOT EXISTS account text;
ALTER TABLE worldmesh_entities ADD COLUMN IF NOT EXISTS character_since bigint NOT NULL DEFAULT 0;
CREATE TABLE IF NOT EXISTS worldmesh_characters (
    account text PRIMARY KEY,
    character_since bigint NOT NULL,
    id bigint NOT NULL,
    kind text NOT NULL,
    x real NOT NULL,
    y real NOT NULL,
    tick bigint NOT NULL,
    components jsonb
);
ALTER TABLE worldmesh_entities ADD COLUMN IF NOT EXISTS z real NOT NULL DEFAULT 0;
ALTER TABLE worldmesh_characters ADD COLUMN IF NOT EXISTS z real NOT NULL DEFAULT 0;
COMMENT ON TABLE worldmesh_entities IS
    'Worldmesh saved entities. components is null for a removed entity (kept a while so a late save cannot bring it back).';
CREATE TABLE IF NOT EXISTS worldmesh_transactions (
    id           text PRIMARY KEY,
    participants bigint[] NOT NULL,
    deadline     bigint,
    record       jsonb NOT NULL
);
CREATE INDEX IF NOT EXISTS worldmesh_transactions_participants
    ON worldmesh_transactions USING gin (participants) WHERE deadline IS NOT NULL;
CREATE INDEX IF NOT EXISTS worldmesh_transactions_deadline
    ON worldmesh_transactions (deadline) WHERE deadline IS NOT NULL;
CREATE TABLE IF NOT EXISTS worldmesh_control (
    singleton boolean PRIMARY KEY CHECK (singleton),
    state jsonb NOT NULL
);
COMMIT;
";

/// Insert or update each entity, unless what's stored is newer (by tick).
const WRITE: &str = "
WITH applied AS (
    INSERT INTO worldmesh_entities (id, kind, x, y, tick, components, account, character_since, z)
    SELECT * FROM unnest($1::bigint[], $2::text[], $3::real[], $4::real[], $5::bigint[], $6::jsonb[], $7::text[], $8::bigint[], $9::real[])
    ON CONFLICT (id) DO UPDATE SET
        kind = EXCLUDED.kind, x = EXCLUDED.x, y = EXCLUDED.y, z = EXCLUDED.z, tick = EXCLUDED.tick,
        components = EXCLUDED.components, saved_at = now(),
        account = CASE WHEN EXCLUDED.components IS NULL THEN worldmesh_entities.account ELSE EXCLUDED.account END,
        character_since = CASE WHEN EXCLUDED.components IS NULL THEN worldmesh_entities.character_since ELSE EXCLUDED.character_since END
    WHERE worldmesh_entities.tick < EXCLUDED.tick
       OR ($10 AND worldmesh_entities.tick = EXCLUDED.tick)
    RETURNING id, kind, x, y, tick, components, account, character_since, z
), characters AS (
    INSERT INTO worldmesh_characters (account, character_since, id, kind, x, y, tick, components, z)
    SELECT DISTINCT ON (account) account, character_since, id, kind, x, y, tick, components, z
    FROM applied WHERE account IS NOT NULL AND id < $11
    ORDER BY account, character_since DESC, id DESC, tick DESC
    ON CONFLICT (account) DO UPDATE SET
        character_since = EXCLUDED.character_since, id = EXCLUDED.id, kind = EXCLUDED.kind,
        x = EXCLUDED.x, y = EXCLUDED.y, z = EXCLUDED.z, tick = EXCLUDED.tick, components = EXCLUDED.components
    WHERE (worldmesh_characters.character_since, worldmesh_characters.id, worldmesh_characters.tick)
        <= (EXCLUDED.character_since, EXCLUDED.id, EXCLUDED.tick)
)
SELECT count(*) FROM applied
";

pub struct PostgresStore {
    config: Config,
    tls: MakeRustlsConnect,
    /// One connection, opened again if it drops.
    client: Mutex<Option<Client>>,
    describe: String,
}

impl PostgresStore {
    /// Connect and create the schema if needed.
    pub async fn connect(url: &str) -> Result<Self> {
        let config: Config = url.parse().context("reading the Postgres URL")?;
        let store = Self {
            describe: describe(&config),
            tls: tls()?,
            config,
            client: Mutex::new(None),
        };
        drop(store.client().await?);
        info!(store = store.describe, "connected to Postgres");
        Ok(store)
    }

    /// The connection, opened (again) if needed.
    async fn client(&self) -> Result<MutexGuard<'_, Option<Client>>> {
        let mut guard = self.client.lock().await;
        if guard.as_ref().is_none_or(Client::is_closed) {
            let (client, connection) = self
                .config
                .connect(self.tls.clone())
                .await
                .with_context(|| format!("connecting to {}", self.describe))?;
            tokio::spawn(async move {
                if let Err(err) = connection.await {
                    warn!(%err, "Postgres connection closed");
                }
            });
            client
                .batch_execute(SCHEMA)
                .await
                .context("initializing the Worldmesh schema")?;
            *guard = Some(client);
        }
        Ok(guard)
    }
}

struct PostgresControl(Client);

impl ControlLease for PostgresControl {
    fn read(&self) -> BoxFuture<'_, Result<Option<Value>>> {
        Box::pin(async move {
            let row = self
                .0
                .query_opt("SELECT state FROM worldmesh_control WHERE singleton", &[])
                .await?;
            Ok(row.map(|r| r.get(0)))
        })
    }

    fn write(&self, state: Value) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.0
                .execute(
                    "INSERT INTO worldmesh_control VALUES (true, $1)
                 ON CONFLICT (singleton) DO UPDATE SET state = EXCLUDED.state",
                    &[&state],
                )
                .await?;
            Ok(())
        })
    }

    fn check(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.0.simple_query("SELECT 1").await?;
            Ok(())
        })
    }
}

async fn write_entities(
    client: &impl GenericClient,
    changes: Vec<Change>,
    allow_equal: bool,
) -> Result<u64> {
    let n = changes.len();
    let (mut ids, mut kinds, mut xs, mut ys, mut ticks, mut components) = (
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
    );
    let mut zs = Vec::with_capacity(n);
    let mut accounts = Vec::with_capacity(n);
    let mut character_starts = Vec::with_capacity(n);
    for c in changes {
        let tick = i64::try_from(c.tick()).unwrap_or(i64::MAX);
        match c {
            Change::Save(e) => {
                character_starts.push(
                    e.character
                        .as_ref()
                        .map_or(0, |c| i64::try_from(c.started_ms).unwrap_or(i64::MAX)),
                );
                accounts.push(e.character.map(|c| c.account));
                ids.push(i64::from(e.id));
                kinds.push(e.kind);
                xs.push(e.x);
                ys.push(e.y);
                zs.push(e.z);
                ticks.push(tick);
                components.push(Some(Value::Object(e.components.into_iter().collect())));
            }
            Change::Remove { id, .. } => {
                character_starts.push(0);
                accounts.push(None);
                ids.push(i64::from(id));
                kinds.push(String::new());
                xs.push(0.0);
                ys.push(0.0);
                zs.push(0.0);
                ticks.push(tick);
                components.push(None);
            }
        }
    }
    let written = client
        .query_one(
            WRITE,
            &[
                &ids,
                &kinds,
                &xs,
                &ys,
                &ticks,
                &components,
                &accounts,
                &character_starts,
                &zs,
                &allow_equal,
                &i64::from(crate::SPAWNED_ID_START),
            ],
        )
        .await
        .context("saving entities")?;
    Ok(written.get::<_, i64>(0) as u64)
}

async fn read_entities(
    client: &impl GenericClient,
    ids: Vec<EntityId>,
) -> Result<Vec<SavedEntity>> {
    let ids: Vec<i64> = ids.into_iter().map(i64::from).collect();
    let rows = client
        .query(
            "SELECT id, kind, x, y, tick, components, account, character_since, z FROM worldmesh_entities \
             WHERE id = ANY($1) AND components IS NOT NULL",
            &[&ids],
        )
        .await
        .context("reading saved entities")?;
    Ok(rows.iter().filter_map(decode_saved).collect())
}

fn decode_saved(r: &tokio_postgres::Row) -> Option<SavedEntity> {
    let id = u32::try_from(r.get::<_, i64>(0)).ok()?;
    let components = match r.get::<_, Value>(5) {
        Value::Object(map) => map.into_iter().collect::<BTreeMap<_, _>>(),
        other => {
            warn!(
                id,
                ?other,
                "a saved entity's components aren't an object; skipped"
            );
            return None;
        }
    };
    let character = r.get::<_, Option<String>>(6).map(|account| Character {
        account,
        started_ms: u64::try_from(r.get::<_, i64>(7)).unwrap_or(0),
    });
    Some(SavedEntity {
        id,
        kind: r.get(1),
        x: r.get(2),
        y: r.get(3),
        z: r.get(8),
        tick: u64::try_from(r.get::<_, i64>(4)).unwrap_or(0),
        components,
        character,
    })
}

impl Store for PostgresStore {
    fn write(&self, changes: Vec<Change>) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let guard = self.client().await?;
            write_entities(guard.as_ref().expect("connected"), changes, true).await?;
            Ok(())
        })
    }

    fn index(&self) -> BoxFuture<'_, Result<Vec<(EntityId, f32, f32)>>> {
        Box::pin(async move {
            Ok(self
                .index_3d()
                .await?
                .into_iter()
                .map(|(id, x, y, _)| (id, x, y))
                .collect())
        })
    }

    fn index_3d(&self) -> BoxFuture<'_, Result<Vec<EntityLocation>>> {
        Box::pin(async move {
            let guard = self.client().await?;
            let rows = guard
                .as_ref()
                .expect("connected")
                .query(
                    "SELECT id, x, y, z FROM worldmesh_entities \
                     WHERE components IS NOT NULL AND id >= $1",
                    &[&i64::from(crate::SPAWNED_ID_START)],
                )
                .await
                .context("listing saved entities")?;
            Ok(rows
                .iter()
                .filter_map(|r| {
                    Some((
                        u32::try_from(r.get::<_, i64>(0)).ok()?,
                        r.get(1),
                        r.get(2),
                        r.get(3),
                    ))
                })
                .collect())
        })
    }

    fn read(&self, ids: Vec<EntityId>) -> BoxFuture<'_, Result<Vec<SavedEntity>>> {
        Box::pin(async move {
            let guard = self.client().await?;
            read_entities(guard.as_ref().expect("connected"), ids).await
        })
    }

    fn locate(&self, ids: Vec<EntityId>) -> BoxFuture<'_, Result<Vec<Checkpoint>>> {
        Box::pin(async move {
            let ids: Vec<i64> = ids.into_iter().map(i64::from).collect();
            let guard = self.client().await?;
            let rows = guard
                .as_ref()
                .expect("connected")
                .query(
                    "SELECT id, x, y, tick, z FROM worldmesh_entities
                 WHERE id = ANY($1) AND components IS NOT NULL",
                    &[&ids],
                )
                .await?;
            Ok(rows
                .iter()
                .filter_map(|r| {
                    Some(Checkpoint {
                        id: u32::try_from(r.get::<_, i64>(0)).ok()?,
                        x: r.get(1),
                        y: r.get(2),
                        z: r.get(4),
                        tick: u64::try_from(r.get::<_, i64>(3)).ok()?,
                    })
                })
                .collect())
        })
    }

    fn recover(&self, ids: Vec<EntityId>, tick: u64) -> BoxFuture<'_, Result<Vec<SavedEntity>>> {
        Box::pin(async move {
            let mut guard = self.client().await?;
            let db = guard.as_mut().expect("connected").transaction().await?;
            let participants: Vec<i64> = ids.iter().copied().map(i64::from).collect();
            // Lock journal rows in the same order as exchange().
            db.execute(
                r#"WITH pending AS (
                    SELECT id FROM worldmesh_transactions WHERE deadline IS NOT NULL
                    AND participants && $1 ORDER BY id FOR UPDATE
                )
                UPDATE worldmesh_transactions t SET deadline = NULL,
                    record = record || '{"decision":"Aborted","votes":{}}'::jsonb
                FROM pending WHERE t.id = pending.id"#,
                &[&participants],
            )
            .await?;
            let tick = i64::try_from(tick)?;
            db.execute(
                "WITH existing AS (
                    SELECT id FROM worldmesh_entities WHERE id = ANY($1)
                    AND components IS NOT NULL AND tick < $2 ORDER BY id FOR UPDATE
                )
                UPDATE worldmesh_entities e SET tick = $2 FROM existing WHERE e.id = existing.id",
                &[&participants, &tick],
            )
            .await?;
            let saved = read_entities(&db, ids).await?;
            db.commit().await?;
            Ok(saved)
        })
    }

    fn claim_character(
        &self,
        character: Character,
        id: EntityId,
        tick: u64,
    ) -> BoxFuture<'_, Result<Option<Checkpoint>>> {
        Box::pin(async move {
            anyhow::ensure!(id < crate::SPAWNED_ID_START, "character needs a player id");
            let mut guard = self.client().await?;
            let db = guard.as_mut().expect("connected").transaction().await?;
            let row = db.query_opt(
                "SELECT id, kind, x, y, tick, components, account, character_since, z
                 FROM worldmesh_characters WHERE account = $1 AND components IS NOT NULL FOR UPDATE",
                &[&character.account],
            ).await?;
            let Some(mut saved) = row.as_ref().and_then(decode_saved) else {
                return Ok(None);
            };
            if saved.id != id || saved.character.as_ref() != Some(&character) {
                saved.id = id;
                saved.tick = saved.tick.max(tick);
                saved.character = Some(character);
                anyhow::ensure!(
                    write_entities(&db, vec![Change::Save(saved.clone())], true).await? == 1,
                    "new player id already holds a newer checkpoint"
                );
            }
            db.commit().await?;
            Ok(Some(Checkpoint::from(&saved)))
        })
    }

    fn forget_removed(&self, older_than: Duration) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async move {
            let guard = self.client().await?;
            let n = guard
                .as_ref()
                .expect("connected")
                .execute(
                    "DELETE FROM worldmesh_entities WHERE components IS NULL \
                     AND saved_at < now() - make_interval(secs => $1)",
                    &[&older_than.as_secs_f64()],
                )
                .await
                .context("forgetting removed entities")?;
            Ok(n)
        })
    }

    fn supports_control_lease(&self) -> bool {
        true
    }

    fn try_control_lease(&self) -> BoxFuture<'_, Result<Option<Box<dyn ControlLease>>>> {
        Box::pin(async move {
            // Never reconnect a lease. A new connection must acquire its own lock.
            let (client, connection) = self.config.connect(self.tls.clone()).await?;
            tokio::spawn(async move {
                if let Err(err) = connection.await {
                    warn!(%err, "Postgres orchestrator connection closed");
                }
            });
            let row = client
                .query_one(
                    "SELECT pg_try_advisory_lock(hashtext('worldmesh orchestrator'))",
                    &[],
                )
                .await?;
            let acquired: bool = row.get(0);
            Ok(acquired.then(|| Box::new(PostgresControl(client)) as Box<dyn ControlLease>))
        })
    }

    fn supports_transactions(&self) -> bool {
        true
    }

    fn exchange(&self, exchange: Exchange) -> BoxFuture<'_, Result<Vec<Transaction>>> {
        Box::pin(async move {
            let mut guard = self.client().await?;
            let client = guard.as_mut().expect("connected");
            let mut db = client.transaction().await?;
            for proposal in exchange.proposals {
                let ids: Vec<i64> = proposal
                    .participants
                    .iter()
                    .copied()
                    .map(i64::from)
                    .collect();
                let deadline = i64::try_from(proposal.expires)?;
                let id = proposal.id.clone();
                let record = serde_json::to_value(Transaction::new(proposal))?;
                db.execute(
                    "INSERT INTO worldmesh_transactions VALUES ($1, $2, $3, $4)
                     ON CONFLICT (id) DO NOTHING",
                    &[&id, &ids, &deadline, &record],
                )
                .await?;
            }
            let owned: Vec<i64> = exchange.owned.into_iter().map(i64::from).collect();
            let tick = i64::try_from(exchange.tick)?;
            let rows = db
                .query(
                    "SELECT record, deadline, participants && $2 AS owned
                 FROM worldmesh_transactions WHERE id = ANY($1)
                 OR (deadline IS NOT NULL AND (participants && $2 OR deadline <= $3))
                 ORDER BY id FOR UPDATE",
                    &[&exchange.watching, &owned, &tick],
                )
                .await?;
            let mut result = Vec::new();
            for row in rows {
                let mut entry: Transaction = serde_json::from_value(row.get(0))?;
                let mut deadline: Option<i64> = row.get(1);
                let owned: bool = row.get(2);
                if let Some(expiry) = deadline {
                    if expiry <= tick
                        || exchange
                            .votes
                            .iter()
                            .any(|v| v.proposal == entry.proposal.id)
                    {
                        let changes = entry.advance(exchange.tick, &exchange.votes);
                        if !changes.is_empty() {
                            let n = changes.len() as u64;
                            let save = db.transaction().await?;
                            let written = write_entities(
                                &save,
                                changes.into_iter().map(Change::Save).collect(),
                                false,
                            )
                            .await?;
                            if written == n {
                                save.commit().await?;
                            } else {
                                save.rollback().await?;
                                entry.abort();
                            }
                        }
                        if entry.decision != Decision::Pending {
                            deadline = None;
                        }
                        db.execute(
                            "UPDATE worldmesh_transactions SET deadline = $2, record = $3 WHERE id = $1",
                            &[&entry.proposal.id, &deadline, &serde_json::to_value(&entry)?],
                        ).await?;
                    }
                }
                if owned || exchange.watching.contains(&entry.proposal.id) {
                    result.push(entry);
                }
            }
            db.commit().await?;
            Ok(result)
        })
    }

    fn abort_pending_transactions(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let guard = self.client().await?;
            guard
                .as_ref()
                .expect("connected")
                .execute(
                    r#"UPDATE worldmesh_transactions SET deadline = NULL,
                    record = record || '{"decision":"Aborted","votes":{}}'::jsonb
                 WHERE deadline IS NOT NULL"#,
                    &[],
                )
                .await?;
            Ok(())
        })
    }

    fn describe(&self) -> String {
        self.describe.clone()
    }
}

/// `postgres://user@host:port/database`, without the password.
fn describe(config: &Config) -> String {
    let host = match config.get_hosts().first() {
        Some(Host::Tcp(h)) => h.clone(),
        #[cfg(unix)]
        Some(Host::Unix(p)) => p.display().to_string(),
        None => "localhost".into(),
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let user = config.get_user().unwrap_or("");
    let db = config.get_dbname().unwrap_or("");
    format!("postgres://{user}@{host}:{port}/{db}")
}

/// TLS with the system's trusted roots (used when the URL's sslmode asks for it).
fn tls() -> Result<MakeRustlsConnect> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(MakeRustlsConnect::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs against a real Postgres when `WORLDMESH_TEST_POSTGRES` holds its URL. It drops
    /// the Worldmesh tables first, so use a throwaway database.
    #[tokio::test]
    async fn behaves_like_a_store() {
        let Ok(url) = std::env::var("WORLDMESH_TEST_POSTGRES") else {
            eprintln!("skipped: set WORLDMESH_TEST_POSTGRES to a throwaway database's URL");
            return;
        };
        let store = PostgresStore::connect(&url).await.unwrap();
        {
            let guard = store.client().await.unwrap();
            guard
                .as_ref()
                .unwrap()
                .batch_execute(
                    "DROP TABLE worldmesh_entities, worldmesh_transactions, worldmesh_control, worldmesh_characters",
                )
                .await
                .unwrap();
        }
        *store.client.lock().await = None; // reconnect, creating the table again
        crate::tests::behaves(&store).await;
        crate::tests::transactions_are_atomic(&store).await;
        crate::tests::recovers_only_the_requested_checkpoints(&store).await;
        crate::tests::account_checkpoints_survive_reuse_of_the_players_id(&store).await;
        {
            let guard = store.client().await.unwrap();
            guard.as_ref().unwrap().batch_execute("
                ALTER TABLE worldmesh_entities DROP COLUMN z;
                ALTER TABLE worldmesh_characters DROP COLUMN z;
                INSERT INTO worldmesh_entities (id, kind, x, y, tick, components)
                VALUES (12345, 'unit', 2, 3, 1, '{}');
                INSERT INTO worldmesh_characters (id, kind, x, y, tick, components, account, character_since)
                VALUES (12345, 'unit', 2, 3, 1, '{}', 'legacy', 0);
            ").await.unwrap();
        }
        *store.client.lock().await = None;
        assert_eq!(store.read(vec![12345]).await.unwrap()[0].z, 0.0);
        let legacy = Character {
            account: "legacy".into(),
            started_ms: 2,
        };
        assert_eq!(
            store
                .claim_character(legacy, 12346, 2)
                .await
                .unwrap()
                .unwrap()
                .z,
            0.0
        );
        let active = store.try_control_lease().await.unwrap().unwrap();
        active
            .write(serde_json::json!({"term": 7, "player_next": 513}))
            .await
            .unwrap();
        assert!(store.try_control_lease().await.unwrap().is_none());
        drop(active);
        let standby = loop {
            if let Some(lease) = store.try_control_lease().await.unwrap() {
                break lease;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(
            standby.read().await.unwrap(),
            Some(serde_json::json!({"term": 7, "player_next": 513}))
        );
        standby.check().await.unwrap();
        assert!(store.describe().starts_with("postgres://"));
        assert!(!store.describe().contains("secret"));
    }
}
