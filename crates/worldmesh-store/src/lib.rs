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

pub use memory::MemoryStore;
pub use postgres::PostgresStore;
pub use saver::Saver;

/// An entity's id (the same as `worldmesh_core::protocol::EntityId`).
pub type EntityId = u32;

/// Entities a game spawns have ids from here up; players' entities have ids below it (the same
/// as `worldmesh_core::protocol::SPAWNED_ID_START`, checked by a test in `worldmesh`).
pub const SPAWNED_ID_START: EntityId = 1 << 31;

/// A future a [`Store`] returns.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// An entity as stored: everything needed to bring it back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedEntity {
    pub id: EntityId,
    /// Its kind's name.
    pub kind: String,
    pub x: f32,
    pub y: f32,
    /// The tick it was saved on: a write older than what's stored is ignored.
    pub tick: u64,
    /// Every component, by name, as JSON.
    pub components: BTreeMap<String, Value>,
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

    /// These entities, as saved. Ones that were never saved, or were removed, are left out.
    fn read(&self, ids: Vec<EntityId>) -> BoxFuture<'_, Result<Vec<SavedEntity>>>;

    /// Forget removal markers older than this. Returns how many.
    fn forget_removed(&self, older_than: Duration) -> BoxFuture<'_, Result<u64>>;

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
            id,
            kind: "bot".into(),
            x: 1.5,
            y: -2.25,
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
