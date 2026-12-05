//! A store that lives in memory: for tests, and for trying saving without a database (it's
//! gone when the process stops).

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::{BoxFuture, Change, EntityId, SavedEntity, Store};

struct Row {
    tick: u64,
    /// None: removed.
    saved: Option<SavedEntity>,
    at: Instant,
}

#[derive(Default)]
pub struct MemoryStore {
    rows: Mutex<BTreeMap<EntityId, Row>>,
}

impl MemoryStore {
    /// Every saved entity that wasn't removed, by id (for tests).
    pub fn entities(&self) -> Vec<SavedEntity> {
        let rows = self.rows.lock().unwrap();
        rows.values().filter_map(|r| r.saved.clone()).collect()
    }

    fn apply(&self, changes: Vec<Change>) {
        let mut rows = self.rows.lock().unwrap();
        for c in changes {
            if rows.get(&c.id()).is_some_and(|r| r.tick > c.tick()) {
                continue;
            }
            let (id, tick) = (c.id(), c.tick());
            let saved = match c {
                Change::Save(e) => Some(e),
                Change::Remove { .. } => None,
            };
            let at = Instant::now();
            rows.insert(id, Row { tick, saved, at });
        }
    }
}

impl Store for MemoryStore {
    fn write(&self, changes: Vec<Change>) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.apply(changes);
            Ok(())
        })
    }

    fn index(&self) -> BoxFuture<'_, Result<Vec<(EntityId, f32, f32)>>> {
        Box::pin(async move {
            Ok(self
                .entities()
                .into_iter()
                .filter(|e| e.id >= crate::SPAWNED_ID_START)
                .map(|e| (e.id, e.x, e.y))
                .collect())
        })
    }

    fn read(&self, ids: Vec<EntityId>) -> BoxFuture<'_, Result<Vec<SavedEntity>>> {
        Box::pin(async move {
            let rows = self.rows.lock().unwrap();
            Ok(ids
                .iter()
                .filter_map(|id| rows.get(id)?.saved.clone())
                .collect())
        })
    }

    fn forget_removed(&self, older_than: Duration) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async move {
            let mut rows = self.rows.lock().unwrap();
            let before = rows.len();
            rows.retain(|_, r| r.saved.is_some() || r.at.elapsed() < older_than);
            Ok((before - rows.len()) as u64)
        })
    }

    fn describe(&self) -> String {
        "memory".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn behaves_like_a_store() {
        crate::tests::behaves(&MemoryStore::default()).await;
    }
}
