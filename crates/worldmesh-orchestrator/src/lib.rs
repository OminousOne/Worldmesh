//! Orchestrator: decides which Server Entity Groups and Spatial Layer Cells are in use, which
//! chunks each Spatial Layer Cell owns, and which group each new entity goes to (players who
//! join, and entities the game spawns, which it also gives ids). It never touches game traffic
//! and never runs game code.
//!
//! Scaling is manual, from the debug panel:
//! - **Groups**: any number. Group processes run as many groups as they're asked to: raising
//!   the count starts new groups on the least busy processes, and once they're all up,
//!   entities are re-split and the ones that move are handed off live. Lowering it hands off
//!   everyone in the groups taken out of use, and stops those groups once they've been empty
//!   for a few seconds.
//! - **Spatial Layer Cells**: changing how many are in use re-splits the chunks. Nothing is
//!   handed off; groups just send their next reports to the new owners.
//!
//! Entities are split by count, keeping neighbours together: sorted along a Hilbert curve
//! (close on the curve means close on the map), cut into equal runs, each run given to the
//! group already holding most of it, so as few entities as possible move.
//!
//! With a store, it brings saved entities back when the world starts. It reads the list of
//! saved entities first (spawns wait for it, and never get a saved id), then, once it has
//! heard from the groups, places the ones not already in the world the same way, and asks each
//! group to load its share (again, for any that don't show up in the group's heartbeats).
//! Restarting the orchestrator alone loads nothing twice: everything still in the world is in
//! the heartbeats.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{info, warn};

use worldmesh_core::config::{partition, WorldConfig};
use worldmesh_core::protocol::{
    Assignment, DebugCommand, EntityId, GroupCommand, GroupCommandKind, GroupId, Heartbeat,
    HostCommand, JoinRequest, NewEntity, PlayerIdRequest, PlayerIds, PlayerLeave, SpawnReceipt, SpawnRequest,
    SPAWNED_ID_START,
};
use worldmesh_core::shutdown::Shutdown;
use worldmesh_core::subjects::{
    gateway_ids_subject, random_process_id, spawn_receipt_subject, ASSIGNMENTS, DEBUG_COMMANDS,
    GROUP_COMMANDS, HEARTBEATS, HOST_COMMANDS, JOINS, PLAYER_IDS, PLAYER_LEAVES, SPATIAL_HEARTBEATS, SPAWNS,
};
use worldmesh_core::{bus, stats, time};
use worldmesh_store::{ControlLease, EntityLocation, Store};

mod control;
mod recovery;
mod sessions;

use recovery::{Lookup, Lost, PlayerJoin, Recovery};

/// A process that hasn't sent a heartbeat for this long is considered dead.
const PROCESS_TIMEOUT: Duration = Duration::from_secs(3);
/// A release isn't repeated for the same entity within this long (the group may not have
/// reported the handoff yet).
const RESEND_MOVE_AFTER: Duration = Duration::from_secs(2);
/// Gateways tell us the highest player id they hold about once a second. After starting, we
/// wait this long before handing out any, so a restarted orchestrator has heard from every
/// gateway and never gives out an id one already has.
const ID_GRACE: Duration = Duration::from_millis(2500);
/// Most player ids one gateway gets at a time.
const MAX_ID_BLOCK: u32 = 256;
/// Saved entities are brought back once the orchestrator has run this long (and heard from
/// every group), so it knows which are still in the world.
const TAKEOVER_GRACE: Duration = Duration::from_secs(1);
const LOAD_AFTER: Duration = Duration::from_secs(4);
/// A group is asked again for a saved entity it hasn't brought back after this long.
const LOAD_AGAIN_AFTER: Duration = Duration::from_secs(5);
/// Times a group is asked for one saved entity before giving up on it.
const LOAD_TRIES: u8 = 3;
/// Saved entities asked for in one command.
const LOAD_BATCH: usize = 500;
/// Removal markers are kept this long (longer than any write could be late).
const KEEP_REMOVED: Duration = Duration::from_secs(3600);

/// The list of saved entities, once read.
type Index = Result<Vec<EntityLocation>>;

/// Bringing saved entities back when the world starts.
#[derive(Debug)]
enum Loading {
    /// The list of saved entities isn't read yet: read it at this time (at once on start, a
    /// second after a failed read). Spawns wait meanwhile, so none gets a saved entity's id.
    Unread(Instant),
    /// Reading the list.
    Reading,
    /// The list, waiting to have heard from the groups.
    Waiting(Vec<EntityLocation>),
    Done,
}

/// Player ids, handed to gateways a few at a time so no two gateways give out the same one.
/// Counts up from 1, never at or below the highest id any gateway says it holds.
#[derive(Debug)]
pub struct PlayerIdBook {
    next: EntityId,
}

impl Default for PlayerIdBook {
    fn default() -> Self {
        Self { next: 1 }
    }
}

impl PlayerIdBook {
    /// Notes the highest id this gateway holds, and gives it the ids it asked for, if any and
    /// if we're `ready` to give ids out.
    pub fn request(&mut self, request: &PlayerIdRequest, ready: bool) -> Option<PlayerIds> {
        self.next = self.next.max(request.above.saturating_add(1));
        if !ready || request.count == 0 {
            return None;
        }
        let count = request.count.min(MAX_ID_BLOCK);
        if self.next.saturating_add(count) > SPAWNED_ID_START {
            // 2³¹ players later: start over. Players connected that long ago are long gone.
            warn!("player ids ran out: starting again from 1");
            self.next = 1;
        }
        let first = self.next;
        self.next += count;
        Some(PlayerIds { first, count })
    }
}

/// Safety limit on groups in use (each one ticks every tick, even empty).
pub const MAX_GROUPS: u32 = 1000;
/// Most fake lag (debug) a group can be given, in ms.
pub const MAX_FAKE_LAG_MS: u32 = 5000;
/// Most fake loss (debug), in % of envelopes and confirmations.
pub const MAX_FAKE_LOSS_PCT: u8 = 90;
/// A group asked for but not heard from after this long is asked for again.
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// A group out of use is stopped once it has been empty this long (past the 1 s it keeps
/// forwarding strays after its last handoff).
const IDLE_BEFORE_STOP: Duration = Duration::from_secs(3);

/// The next id for a spawned entity, counting up from `next` (and around, within the spawned
/// range), skipping ids that are `taken`.
fn free_spawn_id(next: &mut EntityId, taken: impl Fn(EntityId) -> bool) -> EntityId {
    loop {
        let id = *next;
        *next = if id == u32::MAX {
            SPAWNED_ID_START
        } else {
            id + 1
        };
        if !taken(id) {
            return id;
        }
    }
}

/// Split entities between `groups`. Returns entity -> group.
pub fn plan(
    config: &WorldConfig,
    entities: &[(EntityId, f32, f32)],
    groups: &[GroupId],
    current: &BTreeMap<EntityId, GroupId>,
) -> BTreeMap<EntityId, GroupId> {
    let locations: Vec<_> = entities.iter().map(|&(id, x, y)| (id, x, y, 0.0)).collect();
    plan_3d(config, &locations, groups, current)
}

/// Split entities between groups using positions on every axis of the world.
pub fn plan_3d(
    config: &WorldConfig,
    entities: &[EntityLocation],
    groups: &[GroupId],
    current: &BTreeMap<EntityId, GroupId>,
) -> BTreeMap<EntityId, GroupId> {
    if groups.is_empty() {
        return BTreeMap::new();
    }
    let mut sorted: Vec<(u128, EntityId)> = entities
        .iter()
        .map(|&(id, x, y, z)| (config.tile_spatial_index([x, y, z]), id))
        .collect();
    sorted.sort_unstable();
    let (k, n) = (groups.len(), sorted.len());
    let runs: Vec<&[(u128, EntityId)]> = (0..k)
        .map(|r| &sorted[r * n / k..(r + 1) * n / k])
        .collect();
    // overlap[r][g]: how many of run r group g already has.
    let overlap: Vec<Vec<usize>> = runs
        .iter()
        .map(|run| {
            groups
                .iter()
                .map(|g| {
                    run.iter()
                        .filter(|(_, id)| current.get(id) == Some(g))
                        .count()
                })
                .collect()
        })
        .collect();
    let order = best_matching(&overlap);
    let mut out = BTreeMap::new();
    for (r, run) in runs.iter().enumerate() {
        for &(_, id) in run.iter() {
            out.insert(id, groups[order[r]]);
        }
    }
    out
}

/// Give each run a different group, keeping as many entities where they are as possible.
/// Tries every pairing for up to 7 groups; greedy beyond that.
fn best_matching(score: &[Vec<usize>]) -> Vec<usize> {
    let k = score.len();
    if k <= 7 {
        let mut best = (0, (0..k).collect::<Vec<_>>());
        let mut perm: Vec<usize> = (0..k).collect();
        permute(&mut perm, 0, &mut |p| {
            let total: usize = p.iter().enumerate().map(|(r, &g)| score[r][g]).sum();
            if total > best.0 {
                best = (total, p.to_vec());
            }
        });
        return best.1;
    }
    let mut taken = vec![false; k];
    (0..k)
        .map(|r| {
            let g = (0..k)
                .filter(|&g| !taken[g])
                .max_by_key(|&g| (score[r][g], std::cmp::Reverse(g)))
                .expect("one left");
            taken[g] = true;
            g
        })
        .collect()
}

fn permute(p: &mut Vec<usize>, i: usize, visit: &mut impl FnMut(&[usize])) {
    if i == p.len() {
        return visit(p);
    }
    for j in i..p.len() {
        p.swap(i, j);
        permute(p, i + 1, visit);
        p.swap(i, j);
    }
}

/// Up to `n` of `live`: those in `current` first, in their order, then the rest by id.
fn stable_pick(current: &[u32], live: &[u32], n: u32) -> Vec<u32> {
    let mut out: Vec<u32> = current
        .iter()
        .copied()
        .filter(|id| live.contains(id))
        .collect();
    out.extend(live.iter().copied().filter(|id| !current.contains(id)));
    out.truncate(n as usize);
    out
}

struct LiveGroup {
    seen: Instant,
    entities: Vec<EntityLocation>,
    departures: BTreeSet<EntityId>,
}

struct Move {
    at: Instant,
    from: GroupId,
    to: GroupId,
}

struct LoadRequest {
    group: GroupId,
    asked: Instant,
    tries: u8,
}

struct Orchestrator {
    nats: async_nats::Client,
    config: WorldConfig,
    order: Vec<usize>,
    desired_groups: u32,
    desired_spatial: u32,
    groups: BTreeMap<u32, LiveGroup>,
    spatial: BTreeMap<u32, Instant>,
    /// Group processes: when last heard from, and the groups they run.
    hosts: BTreeMap<u32, (Instant, Vec<u32>)>,
    draining_hosts: BTreeSet<u32>,
    draining_spatial: BTreeSet<GroupId>,
    /// Groups asked for and not heard from yet: id -> (process, when asked).
    starting: BTreeMap<u32, (u32, Instant)>,
    /// Groups recently stopped (a late heartbeat from one is ignored).
    stopped: BTreeMap<u32, Instant>,
    /// Unresponsive groups are retired for the life of this orchestrator.
    retired: BTreeSet<GroupId>,
    /// Groups out of use with no entities: since when.
    idle_since: BTreeMap<u32, Instant>,
    current: Option<Assignment>,
    version: u64,
    term: u64,
    lease: Option<Box<dyn ControlLease>>,
    checkpoint_dirty: bool,
    confirmed_spawns: BTreeMap<GroupId, u64>,
    unconfirmed_placements: BTreeMap<EntityId, (GroupId, NewEntity)>,
    last_place_retry: Instant,
    /// Where each entity is, as far as we know: entity -> (group, x, y, z). From heartbeats, plus
    /// what we placed or moved since.
    members: BTreeMap<u32, (u32, f32, f32, f32)>,
    /// Releases sent recently, including both owners while a handoff can still be in flight.
    moves_sent: BTreeMap<EntityId, Move>,
    /// Spawns sent just ahead of a heartbeat may not appear in the first report.
    placements: BTreeMap<EntityId, (GroupId, Instant)>,
    pending_joins: BTreeMap<EntityId, JoinRequest>,
    /// The next id to give an entity the game spawns.
    next_spawn_id: EntityId,
    /// Ids for players, handed to gateways.
    player_ids: PlayerIdBook,
    /// Gateways, and when each last asked for ids (they do about once a second).
    gateways: BTreeMap<u32, Instant>,
    /// Players, by the gateway holding their sessions.
    players: BTreeMap<EntityId, PlayerJoin>,
    /// Bus encoding everyone uses (debug toggle).
    binary_bus: bool,
    /// Fake network lag per group, in ms (debug).
    lag: BTreeMap<u32, u32>,
    /// Fake loss for the whole world, in % (debug).
    fake_loss: u8,
    /// Where saved entities are, if the world saves.
    store: Option<Arc<dyn Store>>,
    sessions: sessions::Directory,
    loading: Loading,
    /// Checkpoints requested from a group, until it reports them.
    pending_loads: BTreeMap<EntityId, LoadRequest>,
    recovery: Recovery,
    /// Ids found in the store are reserved when allocating new ids.
    saved_ids: BTreeSet<EntityId>,
    /// Spawns that arrived before the saved ids were known.
    held_spawns: Vec<SpawnRequest>,
}

impl Orchestrator {
    async fn checkpoint(&mut self) -> Result<()> {
        if let Some(lease) = &self.lease {
            let state = control::Checkpoint {
                term: self.term,
                assignment: self.current.clone(),
                groups: self.desired_groups,
                spatial: self.desired_spatial,
                next_spawn: self.next_spawn_id,
                next_player: self.player_ids.next,
                placed: self.unconfirmed_placements.clone(),
                accepted: self.confirmed_spawns.clone(),
                players: self
                    .players
                    .iter()
                    .map(|(&id, p)| (id, (p.gateway, p.first_tick)))
                    .collect(),
                retired: self.retired.clone(),
                sessions: self.sessions.clone(),
                to_recover: self.recovery.lost.keys().copied().collect(),
                loading: self
                    .pending_loads
                    .iter()
                    .map(|(&id, p)| (id, p.group))
                    .collect(),
            };
            lease.write(serde_json::to_value(state)?).await?;
        }
        self.checkpoint_dirty = false;
        Ok(())
    }

    fn restore_control(&mut self, state: control::Checkpoint, now: Instant) {
        self.term = state.term + 1;
        if let Some(assignment) = state.assignment {
            self.version = assignment.version + 1;
            self.binary_bus = assignment.binary_bus;
            self.fake_loss = assignment.fake_loss;
            self.lag = assignment.group_lag.iter().copied().collect();
            self.current = Some(assignment);
            self.desired_groups = state.groups.max(1);
            self.desired_spatial = state.spatial.max(1);
        }
        self.next_spawn_id = state.next_spawn.max(self.next_spawn_id);
        self.player_ids.next = state.next_player.max(1);
        self.unconfirmed_placements = state.placed;
        self.confirmed_spawns = state.accepted;
        self.retired = state.retired;
        self.sessions = state.sessions;
        self.gateways
            .extend(self.sessions.gateways().map(|id| (id, now)));
        for (id, (gateway, first_tick)) in state.players {
            self.players.insert(
                id,
                PlayerJoin {
                    gateway,
                    first_tick,
                    last_join: now,
                },
            );
            self.gateways.insert(gateway, now);
        }
        for id in state.to_recover {
            if id >= SPAWNED_ID_START {
                self.recovery.lost.insert(id, Lost::Spawned);
            } else if let Some(player) = self.players.get(&id) {
                self.recovery.lost.insert(id, Lost::Player(*player));
            }
        }
        self.recovery.after = Some(now);
        self.pending_loads
            .extend(state.loading.into_iter().map(|(id, group)| {
                (
                    id,
                    LoadRequest {
                        group,
                        asked: now,
                        tries: 0,
                    },
                )
            }));
    }

    async fn retry_placements(&mut self, now: Instant) -> Result<()> {
        if now.duration_since(self.last_place_retry) < Duration::from_millis(500) {
            return Ok(());
        }
        self.last_place_retry = now;
        let active = self.groups_accepting_entities();
        let mut by_group = BTreeMap::<GroupId, Vec<NewEntity>>::new();
        let mut changed = false;
        for (&id, (group, entity)) in &mut self.unconfirmed_placements {
            if !self.groups.contains_key(group) {
                if !self.retired.contains(group) || active.is_empty() {
                    continue;
                }
                *group = active[id as usize % active.len()];
                changed = true;
            }
            by_group.entry(*group).or_default().push(entity.clone());
        }
        if changed {
            self.checkpoint().await?;
        }
        for (group, entities) in by_group {
            self.send_spawn(group, entities).await;
        }
        Ok(())
    }

    async fn send_spawn(&self, group: GroupId, mut entities: Vec<NewEntity>) {
        // Accumulated retries for one group can exceed the size of one original request.
        while !entities.is_empty() {
            let rest = entities.split_off(entities.len().min(100));
            self.send(Some(group), GroupCommandKind::Spawn { entities })
                .await;
            entities = rest;
        }
    }

    /// Move saved entities into the world: start reading them, place them, ask again for any
    /// that haven't come back. `index` delivers the list once read.
    async fn load_saved(
        &mut self,
        started: Instant,
        index: &tokio::sync::mpsc::UnboundedSender<Index>,
    ) -> Result<()> {
        let Some(store) = self.store.clone() else {
            self.loading = Loading::Done;
            return Ok(());
        };
        match &mut self.loading {
            Loading::Unread(at) => {
                if Instant::now() < *at {
                    return Ok(());
                }
                self.loading = Loading::Reading;
                let tx = index.clone();
                let depth = self.config.depth;
                tokio::spawn(async move {
                    let list = if depth == 0 {
                        store.index().await.map(|rows| {
                            rows.into_iter().map(|(id, x, y)| (id, x, y, 0.0)).collect()
                        })
                    } else {
                        store.index_3d().await
                    };
                    let _ = tx.send(list);
                });
            }
            Loading::Waiting(_) => {
                if started.elapsed() < LOAD_AFTER
                    || !self.starting.is_empty()
                    || self.groups_accepting_entities().is_empty()
                {
                    return Ok(());
                }
                let Loading::Waiting(list) = std::mem::replace(&mut self.loading, Loading::Done)
                else {
                    unreachable!()
                };
                self.place_saved(list).await?;
            }
            Loading::Reading | Loading::Done => {}
        }
        Ok(())
    }

    /// The list of saved entities arrived: from now on new entities avoid their ids, and the
    /// spawns that waited for it go ahead.
    async fn saved_listed(&mut self, index: Index) -> Result<()> {
        let list = match index {
            Ok(list) => list,
            Err(err) => {
                warn!(
                    err = format!("{err:#}"),
                    "reading saved entities failed: trying again"
                );
                self.loading = Loading::Unread(Instant::now() + Duration::from_secs(1));
                return Ok(());
            }
        };
        self.saved_ids.extend(list.iter().map(|&(id, ..)| id));
        self.loading = Loading::Waiting(list);
        for request in std::mem::take(&mut self.held_spawns) {
            self.spawn(request).await?;
        }
        Ok(())
    }

    /// Place saved entities that are not in the world or already being loaded.
    async fn place_saved(&mut self, list: Vec<EntityLocation>) -> Result<()> {
        let groups = self.groups_accepting_entities();
        let missing: Vec<_> = list
            .into_iter()
            .filter(|(id, ..)| {
                !self.members.contains_key(id) && !self.pending_loads.contains_key(id)
            })
            .collect();
        if groups.is_empty() || missing.is_empty() {
            return Ok(());
        }
        // Placed like everyone else: the plan keeps neighbours together.
        let mut all: Vec<EntityLocation> = self
            .members
            .iter()
            .map(|(&id, &(_, x, y, z))| (id, x, y, z))
            .collect();
        all.extend(missing.iter().copied());
        let current: BTreeMap<EntityId, GroupId> =
            self.members.iter().map(|(&id, &(g, ..))| (id, g)).collect();
        let planned = plan_3d(&self.config, &all, &groups, &current);
        let now = Instant::now();
        let mut by_group: BTreeMap<GroupId, Vec<EntityId>> = BTreeMap::new();
        for (id, ..) in missing {
            let group = planned.get(&id).copied().unwrap_or(groups[0]);
            self.saved_ids.insert(id);
            self.checkpoint_dirty = true;
            self.pending_loads.insert(
                id,
                LoadRequest {
                    group,
                    asked: now,
                    tries: 1,
                },
            );
            by_group.entry(group).or_default().push(id);
        }
        info!(
            n = by_group.values().map(Vec::len).sum::<usize>(),
            "bringing back saved entities"
        );
        self.checkpoint().await?;
        for (group, ids) in by_group {
            self.ask_to_load(group, ids).await;
        }
        Ok(())
    }

    /// Retry a load only on its current group. Once a group dies, its pending assignments
    /// return through the same fresh-heartbeat check as its other entities.
    async fn retry_loads(&mut self, now: Instant) {
        let mut again: BTreeMap<GroupId, Vec<EntityId>> = BTreeMap::new();
        let mut gave_up = 0;
        self.pending_loads.retain(|&id, request| {
            if self.members.contains_key(&id) {
                return false;
            }
            if now.duration_since(request.asked) < LOAD_AGAIN_AFTER {
                return true;
            }
            if request.tries >= LOAD_TRIES {
                gave_up += 1;
                return false;
            }
            request.asked = now;
            request.tries += 1;
            again.entry(request.group).or_default().push(id);
            true
        });
        if gave_up > 0 {
            warn!(
                n = gave_up,
                "saved entities never came back (see the groups' logs): gave up"
            );
        }
        for (group, ids) in again {
            self.ask_to_load(group, ids).await;
        }
    }

    fn reap_groups(&mut self, now: Instant) {
        let dead: BTreeSet<_> = self
            .groups
            .iter()
            .filter_map(|(&id, group)| {
                (now.duration_since(group.seen) >= PROCESS_TIMEOUT).then_some(id)
            })
            .collect();
        if dead.is_empty() {
            return;
        }
        let mut missing = BTreeSet::new();
        for &group in &dead {
            warn!(
                group = format!("{group:04x}"),
                "Server Entity Group stopped responding"
            );
            if let Some(g) = self.groups.remove(&group) {
                missing.extend(g.entities.into_iter().map(|(id, ..)| id));
            }
            self.idle_since.remove(&group);
        }
        self.retired.extend(dead.iter().copied());
        self.checkpoint_dirty = true;
        missing.extend(
            self.members
                .iter()
                .filter_map(|(&id, (group, ..))| dead.contains(group).then_some(id)),
        );
        // The old group may have stopped reporting a released entity before the new one
        // reported receiving it. Include both ends, and let live heartbeats confirm ownership.
        self.moves_sent.retain(|&id, moved| {
            let lost = dead.contains(&moved.from) || dead.contains(&moved.to);
            if lost {
                missing.insert(id);
            }
            !lost
        });
        self.placements.retain(|&id, (group, _)| {
            let lost = dead.contains(group);
            if lost {
                missing.insert(id);
            }
            !lost
        });
        self.pending_loads.retain(|&id, request| {
            let lost = dead.contains(&request.group);
            if lost {
                missing.insert(id);
            }
            !lost
        });
        self.members.retain(|id, _| !missing.contains(id));
        if self.store.is_some() {
            self.recovery.after = Some(now);
            for id in missing {
                let lost = if id >= SPAWNED_ID_START {
                    Lost::Spawned
                } else if let Some(player) = self.players.get(&id) {
                    Lost::Player(*player)
                } else {
                    continue;
                };
                self.recovery.lost.insert(id, lost);
            }
        }
    }

    fn probe_lost(&mut self, now: Instant, resolved: &tokio::sync::mpsc::UnboundedSender<Lookup>) {
        self.recovery
            .lost
            .retain(|id, _| !self.members.contains_key(id));
        let (Some(after), Some(store)) = (self.recovery.after, self.store.clone()) else {
            return;
        };
        if self.recovery.reading
            || self.groups.is_empty()
            || self.recovery.retry_at.is_some_and(|retry| now < retry)
            || self.groups.values().any(|group| group.seen <= after)
        {
            return;
        }
        let mut ids = self.recovery.candidates(&self.pending_joins);
        // A more recent handoff between live groups can still arrive. Moves involving
        // the failed group were removed when it was retired.
        ids.retain(|id| !self.moves_sent.contains_key(id));
        if ids.is_empty() {
            return;
        }
        self.recovery.reading = true;
        let resolved = resolved.clone();
        tokio::spawn(async move {
            let found = store.locate(ids.clone()).await;
            let _ = resolved.send((after, ids, found));
        });
    }

    async fn found_lost(&mut self, (after, ids, result): Lookup) -> Result<()> {
        self.recovery.reading = false;
        if self.recovery.after != Some(after) || self.groups_accepting_entities().is_empty() {
            return Ok(());
        }
        match result {
            Ok(checkpoints) => {
                self.recovery.retry_at = None;
                self.recovery
                    .lost
                    .retain(|id, _| !self.members.contains_key(id));
                let found = self.recovery.found(ids, checkpoints, &self.pending_joins);
                self.checkpoint_dirty = true;
                self.place_saved(found).await?;
            }
            Err(err) => {
                warn!(%err, "looking up checkpoints for a lost group failed: retrying");
                self.recovery.retry_at = Some(Instant::now() + Duration::from_secs(1));
            }
        }
        Ok(())
    }

    async fn ask_to_load(&self, group: GroupId, ids: Vec<EntityId>) {
        for chunk in ids.chunks(LOAD_BATCH) {
            let cmd = GroupCommand {
                to: Some(group),
                term: self.term,
                kind: GroupCommandKind::Load {
                    ids: chunk.to_vec(),
                },
            };
            bus::publish(&self.nats, GROUP_COMMANDS.to_string(), &cmd).await;
        }
    }

    /// Groups in use: the ones already in use keep their place (so "Group 2" stays Group 2),
    /// extra ones are added in id order, and scaling down drops the last ones.
    fn draining_groups(&self) -> BTreeSet<GroupId> {
        self.draining_hosts
            .iter()
            .filter_map(|id| self.hosts.get(id))
            .flat_map(|(_, groups)| groups.iter().copied())
            .collect()
    }

    fn groups_accepting_entities(&self) -> Vec<GroupId> {
        let draining = self.draining_groups();
        self.active_groups()
            .into_iter()
            .filter(|g| !draining.contains(g))
            .collect()
    }

    fn active_groups(&self) -> Vec<u32> {
        let current = self
            .current
            .as_ref()
            .map(|c| c.groups.as_slice())
            .unwrap_or(&[]);
        let draining = self.draining_groups();
        let mut available: Vec<_> = self
            .groups
            .keys()
            .copied()
            .filter(|g| !draining.contains(g))
            .collect();
        if available.is_empty() {
            // Keep the last live groups serving their existing entities until a replacement arrives.
            available.extend(self.groups.keys().copied());
        }
        stable_pick(current, &available, self.desired_groups)
    }

    fn active_spatial(&self) -> Vec<u32> {
        let current = self
            .current
            .as_ref()
            .map(|c| c.spatial.as_slice())
            .unwrap_or(&[]);
        let mut available: Vec<_> = self
            .spatial
            .keys()
            .copied()
            .filter(|s| !self.draining_spatial.contains(s))
            .collect();
        if available.is_empty() {
            available.extend(self.spatial.keys().copied());
        }
        stable_pick(current, &available, self.desired_spatial)
    }

    fn heartbeat(&mut self, hb: Heartbeat) {
        let now = Instant::now();
        if hb.role == "host" {
            if hb.departed {
                self.hosts.remove(&hb.id);
                self.draining_hosts.remove(&hb.id);
                for id in hb.groups {
                    self.groups.remove(&id);
                    self.retired.insert(id);
                }
                self.checkpoint_dirty = true;
                return;
            }
            if hb.draining {
                self.draining_hosts.insert(hb.id);
            }
            if self.hosts.insert(hb.id, (now, hb.groups)).is_none() {
                info!(
                    process = format!("{:04x}", hb.id),
                    "group process registered"
                );
            }
            return;
        }
        if hb.role == "group"
            && (self.stopped.contains_key(&hb.id) || self.retired.contains(&hb.id))
        {
            return;
        }
        if hb.role == "spatial" {
            if hb.departed {
                self.spatial.remove(&hb.id);
                self.draining_spatial.remove(&hb.id);
                return;
            }
            if hb.draining {
                self.draining_spatial.insert(hb.id);
            }
            if self.spatial.insert(hb.id, now).is_none() {
                info!(
                    spatial = format!("{:04x}", hb.id),
                    "Spatial Layer Cell registered"
                );
            }
            return;
        }
        if !self.groups.contains_key(&hb.id) {
            info!(
                group = format!("{:04x}", hb.id),
                "Server Entity Group registered"
            );
        }
        self.starting.remove(&hb.id);
        self.members.retain(|_, (g, ..)| *g != hb.id);
        for &(id, x, y, z) in &hb.entities {
            self.placements.remove(&id);
            if self.unconfirmed_placements.remove(&id).is_some() {
                self.checkpoint_dirty = true;
            }
            self.members.insert(id, (hb.id, x, y, z));
        }
        self.groups.insert(
            hb.id,
            LiveGroup {
                seen: now,
                entities: hb.entities,
                departures: hb.departures.into_iter().collect(),
            },
        );
    }

    async fn send(&self, to: Option<u32>, kind: GroupCommandKind) {
        bus::publish(
            &self.nats,
            GROUP_COMMANDS.to_string(),
            &GroupCommand {
                to,
                kind,
                term: self.term,
            },
        )
        .await;
    }

    /// Place new entities in the groups in use (counts stay even, neighbours together); nobody
    /// already placed moves.
    async fn place(&mut self, new: Vec<NewEntity>) -> Result<()> {
        let groups = self.groups_accepting_entities();
        if groups.is_empty() || new.is_empty() {
            return Ok(());
        }
        let mut all: Vec<EntityLocation> = self
            .members
            .iter()
            .map(|(&id, &(_, x, y, z))| (id, x, y, z))
            .collect();
        all.extend(new.iter().map(|n| (n.id, n.x, n.y, n.z)));
        let current: BTreeMap<u32, u32> =
            self.members.iter().map(|(&id, &(g, ..))| (id, g)).collect();
        let planned = plan_3d(&self.config, &all, &groups, &current);
        let mut by_group: BTreeMap<u32, Vec<NewEntity>> = BTreeMap::new();
        let now = Instant::now();
        for n in new {
            let g = planned[&n.id];
            self.members.insert(n.id, (g, n.x, n.y, n.z));
            self.placements.insert(n.id, (g, now));
            self.unconfirmed_placements.insert(n.id, (g, n.clone()));
            by_group.entry(g).or_default().push(n);
        }
        self.checkpoint().await?;
        for (g, entities) in by_group {
            info!(
                group = format!("{g:04x}"),
                count = entities.len(),
                "placing entities"
            );
            self.send_spawn(g, entities).await;
        }
        Ok(())
    }

    fn join(&mut self, join: JoinRequest) {
        if !self.sessions.note_join(&join) {
            return;
        }
        if join.owner.is_some() {
            self.checkpoint_dirty = true;
        }
        let now = Instant::now();
        if join.gateway != 0 {
            self.gateways.insert(join.gateway, now);
            let player = self.players.entry(join.id).or_insert(PlayerJoin {
                gateway: join.gateway,
                first_tick: time::current_tick(),
                last_join: now,
            });
            player.last_join = now;
        }
        self.pending_joins.insert(join.id, join);
    }

    fn player_left(&mut self, id: EntityId) {
        self.players.remove(&id);
        self.pending_joins.remove(&id);
        self.placements.remove(&id);
        self.unconfirmed_placements.remove(&id);
        self.checkpoint_dirty = true;
        self.pending_loads.remove(&id);
        self.recovery.lost.remove(&id);
    }

    async fn place_joins(&mut self) -> Result<()> {
        if self.groups_accepting_entities().is_empty() {
            return Ok(());
        }
        let mut pending = std::mem::take(&mut self.pending_joins);
        // A gateway claims its lost player by re-joining with the same id. Wait for the
        // checkpoint lookup, then either load it or go ahead with the encoded join.
        pending.retain(|id, _| !self.members.contains_key(id));
        let mut joins = Vec::new();
        for (id, join) in pending {
            if self.recovery.lost.contains_key(&id)
                || self.pending_loads.contains_key(&id)
                || self.unconfirmed_placements.contains_key(&id)
            {
                self.pending_joins.insert(id, join);
            } else {
                joins.push(NewEntity {
                    character: self.sessions.character(id),
                    id,
                    x: join.x,
                    y: join.y,
                    z: join.z,
                    player: true,
                    kind: join.kind,
                    parts: join.parts,
                });
            }
        }
        self.place(joins).await
    }

    /// A gateway that stopped can't say its players left: remove their entities for it. Also
    /// forget players who are gone (they left, or their group stopped).
    async fn drop_stopped_gateways(&mut self, now: Instant) {
        let stopped: Vec<u32> = self
            .gateways
            .iter()
            .filter(|(_, seen)| now.duration_since(**seen) >= PROCESS_TIMEOUT)
            .map(|(&id, _)| id)
            .collect();
        for gateway in stopped {
            self.gateways.remove(&gateway);
            let mut players: BTreeSet<EntityId> = self
                .players
                .iter()
                .filter(|(_, p)| p.gateway == gateway)
                .map(|(&id, _)| id)
                .collect();
            players.extend(self.sessions.abandon(gateway));
            warn!(
                gateway = format!("{gateway:08x}"),
                players = players.len(),
                "gateway stopped responding: removing its players"
            );
            for id in players {
                self.player_left(id);
                let leave = GroupCommand {
                    to: None,
                    term: self.term,
                    kind: GroupCommandKind::Leave { id },
                };
                bus::publish(&self.nats, GROUP_COMMANDS.to_string(), &leave).await;
            }
        }
        // Joined over 10 s ago and no group has them: they left.
        let members = &self.members;
        self.players.retain(|id, player| {
            members.contains_key(id)
                || self.sessions.holds(*id)
                || self.recovery.lost.contains_key(id)
                || self.pending_loads.contains_key(id)
                || now.duration_since(player.last_join) < Duration::from_secs(10)
        });
    }

    /// Entities the game spawned: give each an id, then place them like joins.
    async fn spawn(&mut self, request: SpawnRequest) -> Result<()> {
        let group = request.from_group;
        let tick = request.tick;
        if tick != 0
            && self
                .confirmed_spawns
                .get(&group)
                .is_some_and(|&seen| tick <= seen)
        {
            self.ack_spawn(group, tick).await;
            return Ok(());
        }
        if self.retired.contains(&group) {
            return Ok(());
        }
        if self.groups_accepting_entities().is_empty()
            || matches!(self.loading, Loading::Unread(_) | Loading::Reading)
        {
            if tick == 0 {
                self.held_spawns.push(request);
            }
            // A group with a numbered batch will resend while no placement is possible.
            return Ok(());
        }
        let mut entities = request.entities;
        for e in &mut entities {
            e.id = free_spawn_id(&mut self.next_spawn_id, |id| {
                self.members.contains_key(&id)
                    || self.saved_ids.contains(&id)
                    || self.recovery.lost.contains_key(&id)
                    || self.pending_loads.contains_key(&id)
                    || self.unconfirmed_placements.contains_key(&id)
            });
            e.player = false;
        }
        if tick != 0 {
            self.confirmed_spawns.insert(group, tick);
        }
        self.place(entities).await?;
        if tick != 0 {
            self.ack_spawn(group, tick).await;
        }
        Ok(())
    }

    async fn ack_spawn(&self, group: GroupId, tick: u64) {
        bus::publish(
            &self.nats,
            spawn_receipt_subject(group),
            &SpawnReceipt { tick },
        )
        .await;
    }

    /// Hand off entities to where the plan wants them. `everyone`: re-split all entities
    /// (groups changed, or regroup asked for); otherwise only those in groups out of use.
    async fn rebalance(&mut self, everyone: bool) {
        let groups = self.active_groups();
        if groups.is_empty() {
            return;
        }
        let now = Instant::now();
        let all: Vec<EntityLocation> = self
            .members
            .iter()
            .map(|(&id, &(_, x, y, z))| (id, x, y, z))
            .collect();
        let current: BTreeMap<u32, u32> =
            self.members.iter().map(|(&id, &(g, ..))| (id, g)).collect();
        let planned = plan_3d(&self.config, &all, &groups, &current);
        let mut by_group: BTreeMap<u32, Vec<(u32, u32)>> = BTreeMap::new();
        for (&id, &to) in &planned {
            let from = current[&id];
            let stranded = !groups.contains(&from);
            let recently = self
                .moves_sent
                .get(&id)
                .is_some_and(|m| now.duration_since(m.at) < RESEND_MOVE_AFTER);
            if from != to
                && (everyone || stranded)
                && !recently
                && !self.unconfirmed_placements.contains_key(&id)
            {
                by_group.entry(from).or_default().push((id, to));
            }
        }
        for (from, moves) in by_group {
            info!(
                group = format!("{from:04x}"),
                count = moves.len(),
                "handing entities off"
            );
            for &(id, to) in &moves {
                self.moves_sent.insert(id, Move { at: now, from, to });
                if let Some(m) = self.members.get_mut(&id) {
                    m.0 = to;
                }
            }
            self.send(Some(from), GroupCommandKind::Release { moves })
                .await;
        }
        self.moves_sent.retain(|_, m| {
            now.duration_since(m.at)
                < Duration::from_millis(worldmesh_core::reliable::GIVE_UP_MS) + PROCESS_TIMEOUT
        });
    }

    /// Ask group processes for more groups until the count asked for is running (or starting),
    /// each new one on the process running the fewest.
    async fn ensure_groups(&mut self) {
        let now = Instant::now();
        self.starting
            .retain(|_, (_, at)| now.duration_since(*at) < START_TIMEOUT);
        let draining = self.draining_groups();
        let have = self.groups.keys().filter(|g| !draining.contains(g)).count()
            + self
                .starting
                .values()
                .filter(|(host, _)| !self.draining_hosts.contains(host))
                .count();
        let want = self.desired_groups as usize;
        if have >= want || self.hosts.is_empty() {
            return;
        }
        let mut load: BTreeMap<u32, usize> = self
            .hosts
            .iter()
            .filter(|(host, _)| !self.draining_hosts.contains(host))
            .map(|(&h, (_, g))| (h, g.len()))
            .collect();
        if load.is_empty() {
            return;
        }
        for (h, _) in self.starting.values() {
            if let Some(load) = load.get_mut(h) {
                *load += 1;
            }
        }
        let mut by_host: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for _ in have..want {
            let host = load
                .iter()
                .min_by_key(|(&h, &n)| (n, h))
                .map(|(&h, _)| h)
                .expect("hosts checked above");
            let id = loop {
                let id = random_process_id(false);
                if !self.groups.contains_key(&id)
                    && !self.starting.contains_key(&id)
                    && !self.stopped.contains_key(&id)
                    && !self.retired.contains(&id)
                {
                    break id;
                }
            };
            *load.get_mut(&host).expect("from load") += 1;
            self.starting.insert(id, (host, now));
            by_host.entry(host).or_default().push(id);
        }
        for (host, start) in by_host {
            info!(
                process = format!("{host:04x}"),
                count = start.len(),
                "starting groups"
            );
            bus::publish(
                &self.nats,
                HOST_COMMANDS.to_string(),
                &HostCommand {
                    host,
                    start,
                    stop: Vec::new(),
                    term: self.term,
                },
            )
            .await;
        }
    }

    /// Stop groups out of use once they've been empty a while.
    async fn stop_idle(&mut self, in_use: &[u32]) {
        let now = Instant::now();
        let busy: BTreeSet<u32> = self
            .members
            .values()
            .map(|&(g, ..)| g)
            .chain(self.pending_loads.values().map(|load| load.group))
            .collect();
        let mut stops: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (&g, group) in &self.groups {
            if in_use.contains(&g) || busy.contains(&g) || !group.departures.is_empty() {
                self.idle_since.remove(&g);
                continue;
            }
            let since = *self.idle_since.entry(g).or_insert(now);
            if now.duration_since(since) < IDLE_BEFORE_STOP {
                continue;
            }
            if let Some((&host, _)) = self.hosts.iter().find(|(host, (_, groups))| {
                !self.draining_hosts.contains(host) && groups.contains(&g)
            }) {
                stops.entry(host).or_default().push(g);
            }
        }
        for (host, stop) in stops {
            for id in &stop {
                self.groups.remove(id);
                self.idle_since.remove(id);
                self.stopped.insert(*id, now);
            }
            info!(
                process = format!("{host:04x}"),
                count = stop.len(),
                "stopping empty groups"
            );
            bus::publish(
                &self.nats,
                HOST_COMMANDS.to_string(),
                &HostCommand {
                    host,
                    start: Vec::new(),
                    stop,
                    term: self.term,
                },
            )
            .await;
        }
        self.stopped
            .retain(|_, at| now.duration_since(*at) < Duration::from_secs(10));
    }

    fn assignment(&self, groups: Vec<u32>, spatial: Vec<u32>) -> Assignment {
        let count = self.config.chunk_count();
        let owners = if spatial.is_empty() {
            vec![0; count]
        } else {
            partition(&self.order, &vec![1.0; count], &spatial)
        };
        Assignment {
            version: self.version,
            chunk_size: self.config.chunk_size,
            chunks_x: self.config.chunks_x(),
            chunks_y: self.config.chunks_y(),
            chunks_z: self.config.chunks_z(),
            owners,
            spatial,
            groups,
            spatial_running: self.spatial.len() as u32,
            groups_running: self.groups.len() as u32,
            group_hosts: self.hosts.len() as u32,
            binary_bus: self.binary_bus,
            group_lag: self.group_lag(),
            fake_loss: self.fake_loss,
            retired_groups: self.retired.iter().copied().collect(),
            term: self.term,
            draining_groups: self.draining_groups().into_iter().collect(),
            draining_spatial: self.draining_spatial.iter().copied().collect(),
        }
    }

    /// Lag for the groups still running, for the assignment.
    fn group_lag(&self) -> Vec<(u32, u32)> {
        self.lag
            .iter()
            .filter(|(g, _)| self.groups.contains_key(g))
            .map(|(&g, &ms)| (g, ms))
            .collect()
    }
}

/// The orchestrator process: starts with `groups` groups and `spatial` Spatial Layer Cells in use.
pub async fn run(
    nats: async_nats::Client,
    config: WorldConfig,
    groups: u32,
    spatial: u32,
    store: Option<Arc<dyn Store>>,
) -> Result<()> {
    bus::with_protocol(
        &nats,
        bus::ProtocolRole::Orchestrator,
        run_orchestrator(nats.clone(), config, groups, spatial, store),
    )
    .await
}

async fn run_orchestrator(
    nats: async_nats::Client,
    config: WorldConfig,
    groups: u32,
    spatial: u32,
    store: Option<Arc<dyn Store>>,
) -> Result<()> {
    let mut shutdown = Shutdown::listen()?;
    stats::spawn_reporter(nats.clone(), "orchestrator", 0);
    if !store.as_ref().is_some_and(|s| s.supports_control_lease()) {
        return run_leader(nats, config, groups, spatial, store, None, &mut shutdown).await;
    }
    let shared = store.as_ref().expect("leadership store");
    loop {
        let lease = tokio::select! {
            signal = shutdown.wait() => {
                signal?;
                stats::READINESS.drain();
                return Ok(());
            }
            attempt = shared.try_control_lease() => attempt,
        };
        match lease {
            Ok(Some(lease)) => {
                match run_leader(
                    nats.clone(),
                    config,
                    groups,
                    spatial,
                    store.clone(),
                    Some(lease),
                    &mut shutdown,
                )
                .await
                {
                    Ok(()) => return Ok(()),
                    Err(err) => warn!(%err, "active orchestrator stopped, retrying leadership"),
                }
            }
            Ok(None) => stats::READINESS.refresh(),
            Err(err) => {
                stats::READINESS.waiting("waiting for the leadership store");
                warn!(%err, "orchestrator leadership unavailable");
            }
        }
        tokio::select! {
            signal = shutdown.wait() => {
                signal?;
                stats::READINESS.drain();
                return Ok(());
            }
            _ = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
    }
}

async fn run_leader(
    nats: async_nats::Client,
    config: WorldConfig,
    groups: u32,
    spatial: u32,
    store: Option<Arc<dyn Store>>,
    lease: Option<Box<dyn ControlLease>>,
    shutdown: &mut Shutdown,
) -> Result<()> {
    stats::READINESS.waiting("starting the active orchestrator");
    let mut group_heartbeats = bus::subscribe::<Heartbeat>(&nats, HEARTBEATS).await?;
    let mut spatial_heartbeats = bus::subscribe::<Heartbeat>(&nats, SPATIAL_HEARTBEATS).await?;
    let mut debug = bus::subscribe::<DebugCommand>(&nats, DEBUG_COMMANDS).await?;
    let mut joins = bus::subscribe::<JoinRequest>(&nats, JOINS).await?;
    let mut sessions = bus::subscribe::<worldmesh_core::protocol::SessionRequest>(
        &nats,
        worldmesh_core::subjects::SESSIONS,
    )
    .await?;
    let mut leaves = bus::subscribe::<PlayerLeave>(&nats, PLAYER_LEAVES).await?;
    let mut spawns = bus::subscribe::<SpawnRequest>(&nats, SPAWNS).await?;
    let mut id_requests = bus::subscribe::<PlayerIdRequest>(&nats, PLAYER_IDS).await?;
    let mut o = Orchestrator {
        nats: nats.clone(),
        config,
        order: config.chunks_in_spatial_order(),
        desired_groups: groups.max(1),
        desired_spatial: spatial.max(1),
        groups: BTreeMap::new(),
        spatial: BTreeMap::new(),
        hosts: BTreeMap::new(),
        draining_hosts: BTreeSet::new(),
        draining_spatial: BTreeSet::new(),
        starting: BTreeMap::new(),
        stopped: BTreeMap::new(),
        retired: BTreeSet::new(),
        idle_since: BTreeMap::new(),
        current: None,
        version: 0,
        term: 0,
        lease,
        checkpoint_dirty: false,
        confirmed_spawns: BTreeMap::new(),
        unconfirmed_placements: BTreeMap::new(),
        last_place_retry: Instant::now(),
        members: BTreeMap::new(),
        moves_sent: BTreeMap::new(),
        placements: BTreeMap::new(),
        pending_joins: BTreeMap::new(),
        sessions: sessions::Directory::default(),
        // Start somewhere new each run, so a restarted orchestrator doesn't reuse recent ids.
        next_spawn_id: SPAWNED_ID_START + ((time::world_ms() / 100) as u32 & 0x3FFF_FFFF),
        player_ids: PlayerIdBook::default(),
        gateways: BTreeMap::new(),
        players: BTreeMap::new(),
        binary_bus: true,
        lag: BTreeMap::new(),
        fake_loss: 0,
        loading: if store.is_some() {
            Loading::Unread(Instant::now())
        } else {
            Loading::Done
        },
        store,
        saved_ids: BTreeSet::new(),
        pending_loads: BTreeMap::new(),
        recovery: Recovery::default(),
        held_spawns: Vec::new(),
    };
    if let Some(lease) = &o.lease {
        let previous = lease.read().await?;
        o.restore_control(
            previous
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default(),
            Instant::now(),
        );
        o.checkpoint().await?;
    }
    bus::set_binary(o.binary_bus);
    let (index_tx, mut index_rx) = tokio::sync::mpsc::unbounded_channel();
    let (lookup_tx, mut lookup_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut last_cleanup = Instant::now();
    let mut last_sessions = Instant::now();
    let mut last_publish = Instant::now();
    let mut last_lease_check = Instant::now();
    let mut last_readiness = Instant::now();
    let started = Instant::now();
    let mut interval = tokio::time::interval(Duration::from_millis(250));
    info!(
        groups = o.desired_groups,
        spatial = o.desired_spatial,
        "orchestrator running"
    );

    loop {
        let mut regroup = false;
        tokio::select! {
            signal = shutdown.wait() => {
                signal?;
                stats::READINESS.drain();
                o.checkpoint().await?;
                nats.flush().await?;
                return Ok(());
            }
            Some(hb) = group_heartbeats.recv() => {
                if matches!(hb.role.as_str(), "group" | "host") {
                    o.heartbeat(hb);
                }
            }
            Some(mut hb) = spatial_heartbeats.recv() => {
                hb.role = "spatial".into();
                o.heartbeat(hb);
            }
            Some(join) = joins.recv() => o.join(join),
            Some(request) = sessions.recv() => {
                let grace = if o.term > 1 { TAKEOVER_GRACE } else { ID_GRACE };
                if started.elapsed() >= grace {
                    o.session_request(request).await?;
                }
            },
            Some(leave) = leaves.recv() => o.player_left(leave.id),
            Some(request) = spawns.recv() => {
                if started.elapsed() >= TAKEOVER_GRACE || o.term == 0 {
                    o.spawn(request).await?;
                }
            },
            Some(index) = index_rx.recv() => o.saved_listed(index).await?,
            Some(lookup) = lookup_rx.recv() => o.found_lost(lookup).await?,
            Some(request) = id_requests.recv() => {
                o.gateways.insert(request.gateway, Instant::now());
                let ready = started.elapsed() >= if o.term > 1 { TAKEOVER_GRACE } else { ID_GRACE };
                if let Some(ids) = o.player_ids.request(&request, ready) {
                    o.checkpoint().await?;
                    bus::publish(&nats, gateway_ids_subject(request.gateway), &ids).await;
                }
            }
            Some(cmd) = debug.recv() => {
                if let Some(n) = cmd.set_groups {
                    o.desired_groups = n.clamp(1, MAX_GROUPS);
                    info!(groups = o.desired_groups, "debug: groups in use");
                }
                if let Some(n) = cmd.set_spatial {
                    o.desired_spatial = n.clamp(1, o.config.chunk_count() as u32);
                    info!(spatial = o.desired_spatial, "debug: Spatial Layer Cells in use");
                }
                regroup = cmd.regroup;
                if let Some((group, ms)) = cmd.set_lag {
                    let ms = ms.min(MAX_FAKE_LAG_MS);
                    if ms == 0 {
                        o.lag.remove(&group);
                    } else {
                        o.lag.insert(group, ms);
                    }
                    info!(group = format!("{group:04x}"), ms, "debug: fake lag");
                }
                if let Some(pct) = cmd.set_loss {
                    o.fake_loss = pct.min(MAX_FAKE_LOSS_PCT);
                    info!(pct = o.fake_loss, "debug: fake loss");
                }
                if let Some(on) = cmd.binary_bus {
                    o.binary_bus = on;
                    bus::set_binary(on);
                    info!(binary = on, "debug: bus encoding");
                }
            }
            _ = interval.tick() => {}
        }

        let now = Instant::now();
        let ready_after = if o.term > 1 { TAKEOVER_GRACE } else { ID_GRACE };
        if let Some(lease) = &o.lease {
            if now.duration_since(last_lease_check) >= Duration::from_millis(250) {
                lease.check().await?;
                last_lease_check = now;
            }
            if started.elapsed() < TAKEOVER_GRACE {
                continue;
            }
        }
        if now.duration_since(started) >= ready_after
            && now.duration_since(last_readiness) >= Duration::from_millis(250)
        {
            stats::READINESS.refresh();
            last_readiness = now;
        }
        o.reap_groups(now);
        if started.elapsed() >= PROCESS_TIMEOUT {
            o.retired.extend(
                o.unconfirmed_placements
                    .values()
                    .map(|(group, _)| *group)
                    .filter(|group| !o.groups.contains_key(group)),
            );
            let lost_loads: Vec<_> = o
                .pending_loads
                .iter()
                .filter(|(_, load)| !o.groups.contains_key(&load.group))
                .map(|(&id, _)| id)
                .collect();
            if !lost_loads.is_empty() {
                o.checkpoint_dirty = true;
                o.recovery.after = Some(now);
                for id in lost_loads {
                    o.pending_loads.remove(&id);
                    if id >= SPAWNED_ID_START {
                        o.recovery.lost.insert(id, Lost::Spawned);
                    } else if let Some(player) = o.players.get(&id) {
                        o.recovery.lost.insert(id, Lost::Player(*player));
                    }
                }
            }
        }
        o.placements
            .retain(|_, (_, placed)| now.duration_since(*placed) < PROCESS_TIMEOUT * 2);
        o.drop_stopped_gateways(now).await;
        if now.duration_since(last_sessions) >= Duration::from_millis(250) {
            last_sessions = now;
            o.service_sessions().await?;
        }
        o.hosts
            .retain(|_, (seen, _)| now.duration_since(*seen) < PROCESS_TIMEOUT);
        o.spatial.retain(|id, seen| {
            let alive = now.duration_since(*seen) < PROCESS_TIMEOUT;
            if !alive {
                warn!(
                    spatial = format!("{id:04x}"),
                    "Spatial Layer Cell stopped responding"
                );
            }
            alive
        });

        o.draining_hosts.retain(|id| o.hosts.contains_key(id));
        o.draining_spatial.retain(|id| o.spatial.contains_key(id));

        // Give group processes a moment to register at startup before asking for more groups
        // (each process brings its first group along).
        if started.elapsed() >= Duration::from_secs(3) {
            o.ensure_groups().await;
        }
        // While new groups are still starting, keep the groups in use as they are: re-split
        // entities once, when they're all up, rather than once per group as each arrives.
        let groups = if o.starting.is_empty() || !o.draining_hosts.is_empty() {
            o.active_groups()
        } else {
            let live = &o.groups;
            o.current
                .as_ref()
                .map(|c| {
                    c.groups
                        .iter()
                        .copied()
                        .filter(|g| live.contains_key(g))
                        .collect()
                })
                .unwrap_or_default()
        };
        let spatial = o.active_spatial();
        let changed = match &o.current {
            None => !groups.is_empty() || !spatial.is_empty(),
            Some(cur) => cur.groups != groups || cur.spatial != spatial,
        };
        let groups_changed = o.current.as_ref().is_none_or(|cur| cur.groups != groups);
        let running_changed = o.current.as_ref().is_some_and(|cur| {
            cur.groups_running != o.groups.len() as u32
                || cur.spatial_running != o.spatial.len() as u32
                || cur.group_hosts != o.hosts.len() as u32
                || cur.binary_bus != o.binary_bus
                || cur.group_lag != o.group_lag()
                || cur.fake_loss != o.fake_loss
                || cur.retired_groups.len() != o.retired.len()
                || cur.term != o.term
                || cur.draining_groups.iter().copied().collect::<BTreeSet<_>>()
                    != o.draining_groups()
                || cur
                    .draining_spatial
                    .iter()
                    .copied()
                    .collect::<BTreeSet<_>>()
                    != o.draining_spatial
        });
        if changed || running_changed {
            if changed {
                o.version += 1;
                let names =
                    |ids: &[u32]| ids.iter().map(|id| format!("{id:04x}")).collect::<Vec<_>>();
                info!(version = o.version, groups = ?names(&groups), spatial = ?names(&spatial), "new assignment");
            }
            o.current = Some(o.assignment(groups.clone(), spatial));
            o.checkpoint().await?;
        }
        if let Some(cur) = &o.current {
            // Republish every second too, so processes that start later catch up.
            if changed
                || running_changed
                || now.duration_since(last_publish) >= Duration::from_secs(1)
            {
                bus::publish(&nats, ASSIGNMENTS.to_string(), cur).await;
                last_publish = now;
            }
        }

        o.stop_idle(&groups).await;
        o.load_saved(started, &index_tx).await?;
        o.retry_loads(now).await;
        o.probe_lost(now, &lookup_tx);
        if let Some(store) = o.store.clone() {
            if now.duration_since(last_cleanup) >= KEEP_REMOVED {
                last_cleanup = now;
                tokio::spawn(async move {
                    if let Err(err) = store.forget_removed(KEEP_REMOVED).await {
                        warn!(err = format!("{err:#}"), "forgetting old removals failed");
                    }
                });
            }
        }
        o.place_joins().await?;
        if !o.held_spawns.is_empty()
            && !o.groups_accepting_entities().is_empty()
            && !matches!(o.loading, Loading::Unread(_) | Loading::Reading)
        {
            for request in std::mem::take(&mut o.held_spawns) {
                o.spawn(request).await?;
            }
        }
        o.retry_placements(now).await?;
        if o.checkpoint_dirty {
            o.checkpoint().await?;
        }
        // Re-split everyone when the groups in use change (or on request); otherwise just make
        // sure nobody is left in a group out of use.
        o.rebalance((changed && groups_changed) || regroup).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use worldmesh_core::codec::splitmix64;

    fn config() -> WorldConfig {
        WorldConfig::default()
    }

    fn plan(
        entities: &[(u32, f32, f32)],
        groups: &[u32],
        current: &BTreeMap<u32, u32>,
    ) -> BTreeMap<u32, u32> {
        super::plan(&config(), entities, groups, current)
    }

    #[test]
    fn group_placement_keeps_entities_at_similar_depths_together() {
        let config = WorldConfig::new_3d(8, 8, 32);
        let locations = [
            (1, 4.0, 4.0, 3.0),
            (2, 4.0, 4.0, 25.0),
            (3, 4.0, 4.0, 4.0),
            (4, 4.0, 4.0, 24.0),
        ];
        let assigned = plan_3d(&config, &locations, &[1, 2], &BTreeMap::new());
        assert_eq!(assigned[&1], assigned[&3]);
        assert_eq!(assigned[&2], assigned[&4]);
        assert_ne!(assigned[&1], assigned[&2]);
    }

    fn scatter(n: u32) -> Vec<(u32, f32, f32)> {
        (0..n)
            .map(|i| {
                (
                    i,
                    (splitmix64(u64::from(i)) % 64) as f32 + 0.5,
                    (splitmix64(u64::from(i) + 999) % 64) as f32 + 0.5,
                )
            })
            .collect()
    }

    fn ask(gateway: u32, count: u32, above: u32) -> PlayerIdRequest {
        PlayerIdRequest {
            gateway,
            count,
            above,
        }
    }

    #[test]
    fn gateways_get_player_ids_no_other_gateway_has() {
        let mut book = PlayerIdBook::default();
        let a = book.request(&ask(1, 32, 0), true).unwrap();
        let b = book.request(&ask(2, 32, 0), true).unwrap();
        assert_eq!((a.first, a.count), (1, 32), "ids start at 1");
        assert_eq!(
            (b.first, b.count),
            (33, 32),
            "the next gateway's start after them"
        );
        assert_eq!(
            book.request(&ask(1, 0, 32), true),
            None,
            "none wanted, none given"
        );
        assert_eq!(
            book.request(&ask(1, 10_000, 32), true).unwrap().count,
            MAX_ID_BLOCK
        );
    }

    #[test]
    fn a_restarted_orchestrator_carries_on_above_every_gateways_ids() {
        // A new orchestrator: gateways tell it what they hold before it gives any out.
        let mut book = PlayerIdBook::default();
        assert_eq!(
            book.request(&ask(1, 32, 4000), false),
            None,
            "still waiting"
        );
        assert_eq!(book.request(&ask(2, 0, 9000), false), None);
        let ids = book.request(&ask(1, 32, 4000), true).unwrap();
        assert_eq!(ids.first, 9001, "above everything any gateway holds");
    }

    fn counts(p: &BTreeMap<u32, u32>, groups: &[u32]) -> Vec<usize> {
        groups
            .iter()
            .map(|g| p.values().filter(|v| *v == g).count())
            .collect()
    }

    #[test]
    fn spawned_ids_skip_saved_and_present_entities_and_wrap_around() {
        let saved = [SPAWNED_ID_START + 1, SPAWNED_ID_START + 2];
        let present = [SPAWNED_ID_START + 4];
        let taken = |id| saved.contains(&id) || present.contains(&id);
        let mut next = SPAWNED_ID_START;
        let ids: Vec<_> = (0..3).map(|_| free_spawn_id(&mut next, taken)).collect();
        assert_eq!(
            ids,
            [SPAWNED_ID_START, SPAWNED_ID_START + 3, SPAWNED_ID_START + 5]
        );
        let mut next = u32::MAX;
        assert_eq!(free_spawn_id(&mut next, taken), u32::MAX);
        assert_eq!(free_spawn_id(&mut next, taken), SPAWNED_ID_START);
    }

    #[test]
    fn entities_are_split_evenly() {
        let p = plan(&scatter(90), &[1, 2, 3], &BTreeMap::new());
        assert_eq!(counts(&p, &[1, 2, 3]), vec![30, 30, 30]);
    }

    #[test]
    fn each_group_gets_a_compact_patch() {
        let entities = scatter(200);
        let p = plan(&entities, &[1, 2, 3, 4], &BTreeMap::new());
        // Average distance to the nearest same-group entity is small compared with a random split.
        let near = |same: bool| {
            let mut total = 0.0;
            for &(id, x, y) in &entities {
                let best = entities
                    .iter()
                    .filter(|o| o.0 != id && (p[&o.0] == p[&id]) == same)
                    .map(|o| ((o.1 - x).powi(2) + (o.2 - y).powi(2)).sqrt())
                    .fold(f32::MAX, f32::min);
                total += best;
            }
            total / entities.len() as f32
        };
        assert!(
            near(true) < 1.6 * near(false),
            "same-group neighbours are about as close as any neighbour"
        );
    }

    #[test]
    fn nobody_moves_when_nothing_changed() {
        let entities = scatter(60);
        let first = plan(&entities, &[1, 2, 3], &BTreeMap::new());
        let again = plan(&entities, &[1, 2, 3], &first);
        assert_eq!(first, again);
        // Even if the group ids come in a different order.
        assert_eq!(plan(&entities, &[3, 1, 2], &first), first);
    }

    #[test]
    fn adding_a_group_moves_about_a_quarter() {
        let entities = scatter(120);
        let three = plan(&entities, &[1, 2, 3], &BTreeMap::new());
        let four = plan(&entities, &[1, 2, 3, 4], &three);
        let moved = four.iter().filter(|(id, g)| three[id] != **g).count();
        assert_eq!(counts(&four, &[1, 2, 3, 4]), vec![30, 30, 30, 30]);
        assert!(moved <= 50, "{moved} of 120 moved");
    }

    #[test]
    fn removing_a_group_rehomes_its_entities() {
        let entities = scatter(90);
        let three = plan(&entities, &[1, 2, 3], &BTreeMap::new());
        let two = plan(&entities, &[1, 2], &three);
        assert!(two.values().all(|g| *g != 3));
        assert_eq!(counts(&two, &[1, 2]), vec![45, 45]);
    }

    #[test]
    fn groups_in_use_keep_their_place() {
        assert_eq!(stable_pick(&[], &[5, 2, 9], 2), vec![5, 2]);
        assert_eq!(
            stable_pick(&[9, 5], &[2, 5, 9], 3),
            vec![9, 5, 2],
            "a new one goes last"
        );
        assert_eq!(
            stable_pick(&[9, 5, 2], &[2, 5, 9], 2),
            vec![9, 5],
            "scaling down drops the last"
        );
        assert_eq!(
            stable_pick(&[9, 5], &[2, 9], 2),
            vec![9, 2],
            "a dead one is replaced"
        );
    }

    #[test]
    fn many_groups_use_the_greedy_matching() {
        let entities = scatter(100);
        let groups: Vec<u32> = (1..=10).collect();
        let p = plan(&entities, &groups, &BTreeMap::new());
        assert!(counts(&p, &groups).iter().all(|&c| c == 10));
        assert_eq!(plan(&entities, &groups, &p), p);
    }
}
