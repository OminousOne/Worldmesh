//! A store that lives in memory: for tests, and for trying saving without a database (it's
//! gone when the process stops).

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::transactions::{Decision, Exchange, Transaction};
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
    journal: Mutex<BTreeMap<String, Transaction>>,
}

impl MemoryStore {
    /// Every saved entity that wasn't removed, by id (for tests).
    pub fn entities(&self) -> Vec<SavedEntity> {
        let rows = self.rows.lock().unwrap();
        rows.values().filter_map(|r| r.saved.clone()).collect()
    }

    fn apply(&self, changes: Vec<Change>) {
        Self::apply_rows(&mut self.rows.lock().unwrap(), changes);
    }

    fn apply_rows(rows: &mut BTreeMap<EntityId, Row>, changes: impl IntoIterator<Item = Change>) {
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

    fn exchange(&self, exchange: Exchange) -> BoxFuture<'_, Result<Vec<Transaction>>> {
        Box::pin(async move {
            let mut journal = self.journal.lock().unwrap();
            let mut rows = self.rows.lock().unwrap();
            for p in exchange.proposals {
                journal
                    .entry(p.id.clone())
                    .or_insert_with(|| Transaction::new(p));
            }
            let mut out = Vec::new();
            for (id, entry) in journal.iter_mut() {
                let interested = exchange.watching.contains(id)
                    || (entry.decision == Decision::Pending
                        && entry
                            .proposal
                            .participants
                            .iter()
                            .any(|p| exchange.owned.contains(p)));
                if interested || entry.proposal.expires <= exchange.tick {
                    let changes = entry.advance(exchange.tick, &exchange.votes);
                    if changes
                        .iter()
                        .any(|s| rows.get(&s.id).is_some_and(|r| r.tick >= s.tick))
                    {
                        entry.abort();
                    } else {
                        Self::apply_rows(&mut rows, changes.into_iter().map(Change::Save));
                    }
                }
                if interested {
                    out.push(entry.clone());
                }
            }
            Ok(out)
        })
    }

    fn recover(&self, ids: Vec<EntityId>, tick: u64) -> BoxFuture<'_, Result<Vec<SavedEntity>>> {
        Box::pin(async move {
            let mut journal = self.journal.lock().unwrap();
            let mut rows = self.rows.lock().unwrap();
            for entry in journal.values_mut() {
                if entry.decision == Decision::Pending
                    && entry
                        .proposal
                        .participants
                        .iter()
                        .any(|id| ids.contains(id))
                {
                    entry.abort();
                }
            }
            Ok(ids
                .into_iter()
                .filter_map(|id| {
                    let row = rows.get_mut(&id)?;
                    let saved = row.saved.as_mut()?;
                    row.tick = row.tick.max(tick);
                    saved.tick = row.tick;
                    Some(saved.clone())
                })
                .collect())
        })
    }

    fn abort_pending_transactions(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            for entry in self.journal.lock().unwrap().values_mut() {
                if entry.decision == Decision::Pending {
                    entry.abort();
                }
            }
            Ok(())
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
        let store = MemoryStore::default();
        crate::tests::behaves(&store).await;
        crate::tests::transactions_are_atomic(&store).await;
        crate::tests::recovers_only_the_requested_checkpoints(&store).await;
    }
}
