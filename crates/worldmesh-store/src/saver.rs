//! Writing in the background: a process queues changes as it simulates, and a task writes
//! them in batches. Several changes to one entity before a write become one (the newest). If
//! the store is unreachable, changes wait and are retried (waiting longer each time), so the
//! simulation never stops for the database.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::{merge, Change, Store};

/// Most changes in one write.
const BATCH: usize = 1000;

#[derive(Default)]
struct Counts {
    written: AtomicU64,
    waiting: AtomicU64,
}

enum Request {
    Write(Vec<Change>),
    Flush(oneshot::Sender<()>),
}

fn collect(
    request: Request,
    waiting: &mut BTreeMap<u32, Change>,
    flushes: &mut Vec<oneshot::Sender<()>>,
) {
    match request {
        Request::Write(changes) => merge(waiting, changes),
        Request::Flush(done) => flushes.push(done),
    }
}

/// A handle for queueing changes; the writing happens on a task it spawned.
#[derive(Clone)]
pub struct Saver {
    tx: UnboundedSender<Request>,
    counts: Arc<Counts>,
}

impl Saver {
    /// Start writing to `store` (needs a Tokio runtime).
    pub fn spawn(store: Arc<dyn Store>) -> Self {
        let (tx, mut rx) = unbounded_channel::<Request>();
        let counts = Arc::new(Counts::default());
        let c = counts.clone();
        tokio::spawn(async move {
            let mut waiting: BTreeMap<u32, Change> = BTreeMap::new();
            let mut flushes = Vec::new();
            let mut backoff = Duration::from_millis(500);
            let mut failing = false;
            loop {
                if waiting.is_empty() {
                    let Some(first) = rx.recv().await else { return };
                    collect(first, &mut waiting, &mut flushes);
                }
                while let Ok(more) = rx.try_recv() {
                    collect(more, &mut waiting, &mut flushes);
                }
                c.waiting.store(waiting.len() as u64, Relaxed);
                if waiting.is_empty() {
                    for done in flushes.drain(..) {
                        let _ = done.send(());
                    }
                    continue;
                }
                let batch: Vec<Change> = {
                    let ids: Vec<u32> = waiting.keys().take(BATCH).copied().collect();
                    ids.iter().filter_map(|id| waiting.remove(id)).collect()
                };
                let n = batch.len();
                match store.write(batch.clone()).await {
                    Ok(()) => {
                        c.written.fetch_add(n as u64, Relaxed);
                        if failing {
                            info!(store = store.describe(), "saving works again");
                            failing = false;
                        }
                        backoff = Duration::from_millis(500);
                        if waiting.is_empty() {
                            for done in flushes.drain(..) {
                                let _ = done.send(());
                            }
                        }
                    }
                    Err(err) => {
                        if !failing {
                            warn!(
                                store = store.describe(),
                                err = format!("{err:#}"),
                                "saving failed: retrying"
                            );
                            failing = true;
                        }
                        // Put them back (anything newer that arrived meanwhile wins).
                        let mut back = BTreeMap::new();
                        merge(&mut back, batch);
                        let newer = std::mem::take(&mut waiting);
                        merge(&mut back, newer.into_values().collect());
                        waiting = back;
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                    }
                }
            }
        });
        Self { tx, counts }
    }

    /// Write these changes soon.
    pub fn queue(&self, changes: Vec<Change>) {
        if !changes.is_empty() {
            let _ = self.tx.send(Request::Write(changes));
        }
    }

    /// Wait for every change queued before this call to reach the store.
    pub async fn flush(&self) -> anyhow::Result<()> {
        let (done, wait) = oneshot::channel();
        self.tx
            .send(Request::Flush(done))
            .map_err(|_| anyhow::anyhow!("saver stopped"))?;
        wait.await?;
        Ok(())
    }

    /// Entities written since the last call.
    pub fn take_written(&self) -> u64 {
        self.counts.written.swap(0, Relaxed)
    }

    /// Changes waiting to be written (as of the last write).
    pub fn waiting(&self) -> u64 {
        self.counts.waiting.load(Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::saved;
    use crate::{BoxFuture, EntityId, MemoryStore, SavedEntity};
    use std::sync::atomic::AtomicBool;

    /// A store that fails until told otherwise.
    struct Flaky {
        inner: MemoryStore,
        up: AtomicBool,
    }

    impl Store for Flaky {
        fn write(&self, changes: Vec<Change>) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin(async move {
                if !self.up.load(Relaxed) {
                    anyhow::bail!("down");
                }
                self.inner.write(changes).await
            })
        }
        fn index(&self) -> BoxFuture<'_, anyhow::Result<Vec<(EntityId, f32, f32)>>> {
            self.inner.index()
        }
        fn read(&self, ids: Vec<EntityId>) -> BoxFuture<'_, anyhow::Result<Vec<SavedEntity>>> {
            self.inner.read(ids)
        }
        fn forget_removed(&self, d: Duration) -> BoxFuture<'_, anyhow::Result<u64>> {
            self.inner.forget_removed(d)
        }
        fn describe(&self) -> String {
            "flaky".into()
        }
    }

    #[tokio::test]
    async fn a_flush_waits_for_queued_writes() {
        let store = Arc::new(MemoryStore::default());
        let saver = Saver::spawn(store.clone());
        for id in 1..=1_100 {
            saver.queue(vec![Change::Save(saved(id, 20, 42))]);
        }
        saver.flush().await.unwrap();
        assert_eq!(store.entities().len(), 1_100);
    }

    #[tokio::test]
    async fn changes_wait_while_the_store_is_down_and_the_newest_one_is_written() {
        let store = Arc::new(Flaky {
            inner: MemoryStore::default(),
            up: AtomicBool::new(false),
        });
        let saver = Saver::spawn(store.clone());
        saver.queue(vec![Change::Save(saved(1, 10, 1))]);
        tokio::time::sleep(Duration::from_millis(50)).await;
        saver.queue(vec![
            Change::Save(saved(1, 20, 2)),
            Change::Save(saved(2, 20, 3)),
        ]);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(store.inner.entities().is_empty());
        store.up.store(true, Relaxed);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let mut got = store.inner.entities();
        got.sort_by_key(|e| e.id);
        assert_eq!(got, vec![saved(1, 20, 2), saved(2, 20, 3)]);
        assert_eq!(saver.take_written(), 2);
    }
}
