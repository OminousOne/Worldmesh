//! Saving and loading entities.
//!
//! A world saves the entities of the kinds the game marks with `World::saved`: each Server
//! Entity Group writes its own (only the ones that changed, a few each tick) through a
//! [`Saver`], and when a world starts, the orchestrator reads the [`Store::index`] and has
//! groups [`Store::read`] their share back.
//!
//! What's stored per entity is a [`SavedEntity`]: its id, kind, position, the tick it was saved
//! on, and every component as JSON, by name, so the data stays readable and survives the game
//! adding components or fields. Every write carries a tick, and a store ignores a change older
//! than what it already has for that entity: a group writing late (say, just before the entity
//! moved to another group) never overwrites newer data. Removals are kept as markers for the
//! same reason, and forgotten after a while ([`Store::forget_removed`]).
//!
//! Stores: [`PostgresStore`] (`postgres://…`), and [`MemoryStore`] for tests. [`open`] picks
//! one from a URL.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod memory;
mod postgres;
mod saver;
pub mod transactions;

pub use memory::MemoryStore;
pub use postgres::PostgresStore;
pub use saver::Saver;

/// An entity's id (the same as `worldmesh_core::protocol::EntityId`).
pub type EntityId = u32;

/// The position of a saved entity, as (id, x, y, z).
pub type EntityLocation = (EntityId, f32, f32, f32);

/// Entities a game spawns have ids from here up; players' entities have ids below it (the same
/// as `worldmesh_core::protocol::SPAWNED_ID_START`, checked by a test in `worldmesh`).
pub const SPAWNED_ID_START: EntityId = 1 << 31;

/// A future a [`Store`] returns.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Stable account identity and the start of its current character incarnation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Character {
    pub account: String,
    pub started_ms: u64,
}

/// An entity as stored: everything needed to bring it back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedEntity {
    pub id: EntityId,
    /// Its kind's name.
    pub kind: String,
    pub x: f32,
    pub y: f32,
    #[serde(default)]
    pub z: f32,
    /// The tick it was saved on: a write older than what's stored is ignored.
    pub tick: u64,
    /// Every component, by name, as JSON.
    pub components: BTreeMap<String, Value>,
    /// Older checkpoints and anonymous players have no account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character: Option<Character>,
}

/// A saved entity's location and checkpoint tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Checkpoint {
    pub id: EntityId,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub tick: u64,
}

impl From<&SavedEntity> for Checkpoint {
    fn from(saved: &SavedEntity) -> Self {
        Self {
            id: saved.id,
            x: saved.x,
            y: saved.y,
            z: saved.z,
            tick: saved.tick,
        }
    }
}

/// One change to the store.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Save(SavedEntity),
    /// The entity was removed on tick `tick`.
    Remove {
        id: EntityId,
        tick: u64,
    },
}

impl Change {
    pub fn id(&self) -> EntityId {
        match self {
            Change::Save(e) => e.id,
            Change::Remove { id, .. } => *id,
        }
    }

    pub fn tick(&self) -> u64 {
        match self {
            Change::Save(e) => e.tick,
            Change::Remove { tick, .. } => *tick,
        }
    }
}

/// The dedicated database session holding the orchestrator's advisory lock.
pub trait ControlLease: Send + Sync {
    /// The previous leader's checkpoint, if it saved one.
    fn read(&self) -> BoxFuture<'_, Result<Option<Value>>>;
    /// Persist state before publishing changes that depend on it.
    fn write(&self, state: Value) -> BoxFuture<'_, Result<()>>;
    /// Fail if the session that owns the lock is gone.
    fn check(&self) -> BoxFuture<'_, Result<()>>;
}

/// Where a world's entities are saved.
pub trait Store: Send + Sync + 'static {
    /// Apply these changes. A change older (by tick) than what's stored for its entity is
    /// ignored. At most one change per entity.
    fn write(&self, changes: Vec<Change>) -> BoxFuture<'_, Result<()>>;

    /// Every saved entity that wasn't removed, except players': (id, x, y). This is the list
    /// a world brings back when it starts, and nobody holds a saved player's character until
    /// a player claims it, so players' entities (ids below [`SPAWNED_ID_START`]) are left out.
    /// [`Store::read`] still returns them by id.
    fn index(&self) -> BoxFuture<'_, Result<Vec<(EntityId, f32, f32)>>>;

    /// The startup index with all three coordinates. Stores can override this to list only
    /// positions without reading the entity contents.
    fn index_3d(&self) -> BoxFuture<'_, Result<Vec<EntityLocation>>> {
        Box::pin(async move {
            let mut locations = Vec::new();
            for batch in self.index().await?.chunks(500) {
                let ids = batch.iter().map(|&(id, ..)| id).collect();
                locations.extend(
                    self.read(ids)
                        .await?
                        .into_iter()
                        .map(|e| (e.id, e.x, e.y, e.z)),
                );
            }
            Ok(locations)
        })
    }

    /// These entities, as saved. Ones that were never saved, or were removed, are left out.
    fn read(&self, ids: Vec<EntityId>) -> BoxFuture<'_, Result<Vec<SavedEntity>>>;

    /// Locate these saved entities without loading their components into the orchestrator.
    fn locate(&self, ids: Vec<EntityId>) -> BoxFuture<'_, Result<Vec<Checkpoint>>> {
        Box::pin(async move { Ok(self.read(ids).await?.iter().map(Checkpoint::from).collect()) })
    }

    /// Restore checkpoints and fence off older writes at `tick`. A transaction-capable
    /// store must abort unfinished transactions touching these ids in the same operation.
    fn recover(&self, ids: Vec<EntityId>, _tick: u64) -> BoxFuture<'_, Result<Vec<SavedEntity>>> {
        self.read(ids)
    }

    /// Claim the current account checkpoint under a newly allocated player id.
    /// Retrying with the same identity and id returns the same checkpoint.
    fn claim_character(
        &self,
        _character: Character,
        _id: EntityId,
        _tick: u64,
    ) -> BoxFuture<'_, Result<Option<Checkpoint>>> {
        Box::pin(async { Ok(None) })
    }

    /// Forget removal markers older than this. Returns how many.
    fn forget_removed(&self, older_than: Duration) -> BoxFuture<'_, Result<u64>>;

    /// Whether this store can coordinate active and standby orchestrators.
    fn supports_control_lease(&self) -> bool {
        false
    }

    /// Try to become the active orchestrator. Dropping the lease releases it.
    fn try_control_lease(&self) -> BoxFuture<'_, Result<Option<Box<dyn ControlLease>>>> {
        Box::pin(async { bail!("this store does not support orchestrator failover") })
    }

    /// Whether this store can coordinate transactions across group processes.
    fn supports_transactions(&self) -> bool {
        false
    }

    /// Advance the shared transaction journal and read proposals and decisions.
    fn exchange(
        &self,
        _exchange: transactions::Exchange,
    ) -> BoxFuture<'_, Result<Vec<transactions::Transaction>>> {
        Box::pin(async { bail!("this store does not support transactions") })
    }

    /// Abort unfinished proposals before loading a saved world after a restart.
    fn abort_pending_transactions(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// What it is, for logs (without passwords).
    fn describe(&self) -> String;
}

/// Open the store a URL names: `postgres://user:password@host/database` (or `postgresql://`)
/// for Postgres, `memory` for one that lives (and dies) with the process (for tests: the
/// processes of a world each need to reach the same store).
pub async fn open(url: &str) -> Result<Arc<dyn Store>> {
    let url = url.trim();
    if url == "memory" || url.starts_with("memory:") {
        return Ok(Arc::new(MemoryStore::default()));
    }
    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        return Ok(Arc::new(PostgresStore::connect(url).await?));
    }
    bail!("unknown store {url:?}: use postgres://user:password@host/database, or memory")
}

/// Keep, per entity, the change with the highest tick.
pub(crate) fn merge(into: &mut BTreeMap<EntityId, Change>, changes: Vec<Change>) {
    for c in changes {
        match into.get(&c.id()) {
            Some(old) if old.tick() > c.tick() => {}
            _ => {
                into.insert(c.id(), c);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub fn saved(id: EntityId, tick: u64, hp: i64) -> SavedEntity {
        SavedEntity {
            character: None,
            id,
            kind: "bot".into(),
            x: 1.5,
            y: -2.25,
            z: 4.75,
            tick,
            components: BTreeMap::from([
                ("health".to_string(), json!({ "hp": hp, "max": 100 })),
                ("name".to_string(), json!("Ann \u{e9} \"quoted\"")),
                ("blob".to_string(), json!([0, 255, 7])),
                ("big".to_string(), json!(u64::MAX)),
                ("frac".to_string(), json!(0.1_f32 as f64)),
            ]),
        }
    }

    /// The behaviour every store must have.
    pub async fn behaves(store: &dyn Store) {
        // Two entities a game spawned, which a world brings back when it starts.
        let (a, b) = (SPAWNED_ID_START, SPAWNED_ID_START + 1);
        store
            .write(vec![
                Change::Save(saved(a, 100, 50)),
                Change::Save(saved(b, 100, 60)),
            ])
            .await
            .unwrap();
        // Older than what's stored: ignored.
        store
            .write(vec![Change::Save(saved(a, 90, 1))])
            .await
            .unwrap();
        let got = store.read(vec![a, b, b + 1]).await.unwrap();
        let mut got: Vec<_> = got.into_iter().map(|e| (e.id, e)).collect();
        got.sort_by_key(|(id, _)| *id);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].1, saved(a, 100, 50), "kept the newer one, exactly");
        assert!(store
            .index_3d()
            .await
            .unwrap()
            .contains(&(a, 1.5, -2.25, 4.75)));
        // A player's entity is saved and reads back, but it isn't in the index: nobody holds
        // somebody's character until they claim it.
        store
            .write(vec![Change::Save(saved(7, 100, 70))])
            .await
            .unwrap();
        assert_eq!(store.read(vec![7]).await.unwrap(), vec![saved(7, 100, 70)]);
        assert!(
            store
                .index()
                .await
                .unwrap()
                .iter()
                .all(|&(id, ..)| id >= SPAWNED_ID_START),
            "players' entities aren't in the index"
        );
        // Removed: gone from the index and reads; a late save from before can't bring it back.
        store
            .write(vec![Change::Remove { id: b, tick: 110 }])
            .await
            .unwrap();
        store
            .write(vec![Change::Save(saved(b, 105, 61))])
            .await
            .unwrap();
        let mut index = store.index().await.unwrap();
        index.sort_by_key(|(id, ..)| *id);
        assert_eq!(index, vec![(a, 1.5, -2.25)]);
        assert!(store.read(vec![b]).await.unwrap().is_empty());
        // A newer save does (an id reused later).
        store
            .write(vec![Change::Save(saved(b, 120, 62))])
            .await
            .unwrap();
        assert_eq!(store.read(vec![b]).await.unwrap(), vec![saved(b, 120, 62)]);
        // Removal markers are forgotten after a while.
        store
            .write(vec![Change::Remove { id: a, tick: 130 }])
            .await
            .unwrap();
        assert_eq!(
            store
                .forget_removed(Duration::from_secs(3600))
                .await
                .unwrap(),
            0
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            store
                .forget_removed(Duration::from_millis(10))
                .await
                .unwrap(),
            1
        );
    }

    pub async fn transactions_are_atomic(store: &dyn Store) {
        use transactions::{Decision, Exchange, Proposal, Vote};

        let ids = vec![1, 2];
        store
            .write(vec![
                Change::Save(saved(1, 10, 10)),
                Change::Save(saved(2, 10, 0)),
            ])
            .await
            .unwrap();

        for (id, tick, want) in [
            ("commit", 20, Decision::Committed(22)),
            ("stale", 24, Decision::Aborted),
        ] {
            let p = Proposal {
                id: id.into(),
                name: "transfer".into(),
                participants: ids.clone(),
                body: vec![],
                expires: 30,
            };
            let first = Exchange {
                tick,
                owned: vec![1],
                watching: vec![id.into()],
                proposals: vec![p],
                votes: vec![Vote {
                    proposal: id.into(),
                    participant: 1,
                    change: Some(saved(1, tick, 7)),
                }],
            };
            let one = store.exchange(first.clone()).await.unwrap();
            assert_eq!(one[0].decision, Decision::Pending);
            assert!(one[0].prepared(1));

            // The first side is invisible before the final vote, including after retries.
            store.exchange(first).await.unwrap();
            let second = Exchange {
                tick: tick + 1,
                owned: vec![2],
                watching: vec![id.into()],
                votes: vec![Vote {
                    proposal: id.into(),
                    participant: 2,
                    change: Some(saved(2, tick, 3)),
                }],
                ..Exchange::default()
            };
            if id == "commit" {
                let before = store.read(ids.clone()).await.unwrap();
                assert!(before.contains(&saved(1, 10, 10)));
                assert!(before.contains(&saved(2, 10, 0)));
            } else {
                // One row qualifies for the write. The newer second row must make the
                // store roll the first one back, too.
                store
                    .write(vec![Change::Save(saved(2, 27, 3))])
                    .await
                    .unwrap();
            }
            assert_eq!(
                store.exchange(second.clone()).await.unwrap()[0].decision,
                want
            );
            assert_eq!(store.exchange(second).await.unwrap()[0].decision, want);
            if id == "commit" {
                store
                    .write(vec![Change::Save(saved(1, tick + 1, 10))])
                    .await
                    .unwrap();
            }
        }
        let after = store.read(ids).await.unwrap();
        assert!(after.contains(&saved(1, 22, 7)));
        assert!(after.contains(&saved(2, 27, 3)));

        let unfinished = Exchange {
            tick: 28,
            watching: vec!["unfinished".into()],
            proposals: vec![Proposal {
                id: "unfinished".into(),
                name: "transfer".into(),
                participants: vec![1, 2],
                body: vec![],
                expires: 35,
            }],
            ..Exchange::default()
        };
        store.exchange(unfinished.clone()).await.unwrap();
        store.abort_pending_transactions().await.unwrap();
        assert_eq!(
            store.exchange(unfinished).await.unwrap()[0].decision,
            Decision::Aborted,
            "a retried proposal cannot reopen after a restart"
        );
    }

    pub async fn recovers_only_the_requested_checkpoints(store: &dyn Store) {
        use transactions::{Decision, Exchange, Proposal, Vote};

        store
            .write(vec![
                Change::Save(saved(41, 100, 10)),
                Change::Save(saved(42, 110, 0)),
            ])
            .await
            .unwrap();
        let proposal = |name: &str, participants| Proposal {
            id: name.into(),
            name: "transfer".into(),
            participants,
            body: vec![],
            expires: 200,
        };
        let lookup = Exchange {
            tick: 120,
            watching: vec!["recover-target".into(), "unrelated".into()],
            proposals: vec![
                proposal("recover-target", vec![41, 42]),
                proposal("unrelated", vec![2, 3]),
            ],
            votes: vec![Vote {
                proposal: "recover-target".into(),
                participant: 41,
                change: Some(saved(41, 120, 7)),
            }],
            ..Exchange::default()
        };
        store.exchange(lookup.clone()).await.unwrap();
        let checkpoints = store.locate(vec![41, 44]).await.unwrap();
        assert_eq!(checkpoints, [Checkpoint::from(&saved(41, 100, 10))]);
        assert_eq!(
            store.recover(vec![41, 44], 130).await.unwrap(),
            [saved(41, 130, 10)]
        );

        // A write from the failed group cannot replace the state the live group restored.
        store
            .write(vec![Change::Save(saved(41, 129, 21))])
            .await
            .unwrap();
        assert_eq!(store.read(vec![41]).await.unwrap(), [saved(41, 130, 10)]);
        let entries = store
            .exchange(Exchange {
                tick: 131,
                watching: lookup.watching,
                votes: vec![Vote {
                    proposal: "recover-target".into(),
                    participant: 42,
                    change: Some(saved(42, 131, 3)),
                }],
                ..Exchange::default()
            })
            .await
            .unwrap();
        assert_eq!(entries[0].decision, Decision::Aborted);
        assert_eq!(entries[1].decision, Decision::Pending);
        assert_eq!(store.read(vec![42]).await.unwrap(), [saved(42, 110, 0)]);
    }

    pub async fn account_checkpoints_survive_reuse_of_the_players_id(store: &dyn Store) {
        let account = |started_ms| Character {
            account: "test-ada".into(),
            started_ms,
        };
        let mut first = saved(51, 100, 73);
        first.character = Some(account(90));
        store
            .write(vec![Change::Save(first.clone())])
            .await
            .unwrap();
        // An id can later be assigned to another player. That must not hide the character.
        store
            .write(vec![Change::Save(saved(51, 110, 12))])
            .await
            .unwrap();
        assert_eq!(
            store
                .claim_character(account(150), 52, 120)
                .await
                .unwrap()
                .unwrap()
                .id,
            52
        );
        let second = store.read(vec![52]).await.unwrap().pop().unwrap();
        assert_eq!(second.components, first.components);
        assert_eq!(second.character, Some(account(150)));
        assert_eq!(
            store
                .claim_character(account(150), 52, 121)
                .await
                .unwrap()
                .unwrap()
                .tick,
            120
        );

        // A late save from an earlier incarnation cannot take the account back.
        first.tick = 140;
        first
            .components
            .insert("health".into(), json!({"hp": 1, "max": 100}));
        store.write(vec![Change::Save(first)]).await.unwrap();
        store
            .claim_character(account(200), 53, 150)
            .await
            .unwrap()
            .unwrap();
        let third = store.read(vec![53]).await.unwrap().pop().unwrap();
        assert_eq!(third.components, second.components);
        assert_eq!(third.character, Some(account(200)));
        assert!(store
            .index()
            .await
            .unwrap()
            .iter()
            .all(|(id, ..)| *id >= SPAWNED_ID_START));

        store
            .write(vec![Change::Remove { id: 53, tick: 160 }])
            .await
            .unwrap();
        assert!(store
            .claim_character(account(250), 54, 170)
            .await
            .unwrap()
            .is_none());
    }

    #[test]
    fn legacy_checkpoints_have_no_account_to_claim() {
        let mut row = serde_json::to_value(saved(7, 100, 42)).unwrap();
        row.as_object_mut().unwrap().remove("character");
        row.as_object_mut().unwrap().remove("z");
        let loaded: SavedEntity = serde_json::from_value(row).unwrap();
        assert!(loaded.character.is_none());
        assert_eq!(loaded.z, 0.0);
    }

    #[test]
    fn merging_keeps_the_newest_change_per_entity() {
        let mut m = BTreeMap::new();
        merge(
            &mut m,
            vec![Change::Save(saved(1, 10, 1)), Change::Save(saved(2, 10, 1))],
        );
        merge(
            &mut m,
            vec![
                Change::Save(saved(1, 5, 2)),
                Change::Remove { id: 2, tick: 11 },
            ],
        );
        assert_eq!(m[&1], Change::Save(saved(1, 10, 1)));
        assert_eq!(m[&2], Change::Remove { id: 2, tick: 11 });
    }

    #[tokio::test]
    async fn open_picks_a_store_from_the_url() {
        assert_eq!(open("memory").await.unwrap().describe(), "memory");
        assert!(open("redis://x").await.is_err());
    }
}
