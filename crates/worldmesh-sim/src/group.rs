//! Server Entity Groups: each simulates a set of entities, wherever they stand.
//!
//! A group owns entities, not land: an entity walking anywhere stays in its group. Entities
//! only change groups when the orchestrator says so (scaling up or down, or regrouping), with
//! a live handoff: the entity's record (its data, pending inputs and recent history) travels
//! to the new group, and the old one forwards anything that still arrives for it. The old group
//! keeps the record until the new one confirms it arrived, and sends it again until then.
//!
//! Each tick a group:
//! 1. delivers last tick's commands and actions (to an entity, an area or everyone) in a fixed
//!    order, to every handler registered for them,
//! 2. runs the systems, stage by stage, for every entity (with its player's inputs due this tick),
//! 3. reports its entities (and their questions, and events) to the Spatial Layer Cells whose
//!    areas they stand in, hands off what it was told to, and publishes its envelopes: new
//!    ones, copies of sure ones nobody confirmed yet, and its confirmations of what it got
//!    (see [`worldmesh_core::reliable`]);
//! 4. with a store, saves its entities of saved kinds that changed: each is checked once per
//!    save period (spread over the ticks), new ones and removals right away (see
//!    [`worldmesh_store`]).
//!
//! One process (a "group host") runs any number of groups.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tracing::{debug, info, warn};

use crate::entity::{Entity, Meta, Record};
use crate::me::{Incoming, Me, Requests};
use crate::transaction::{
    Participant, Prepared, TransactionContext, TransactionOutcome, Transactions,
};
use crate::world::{Lifecycle, Rules};
use worldmesh_core::config::WorldConfig;
use worldmesh_core::protocol::{
    AckTo, Acks, Address, Assignment, BusKind, BusMsg, DebugReport, EntityId, Envelope, EventAt,
    Facts, GroupCommand, GroupCommandKind, GroupId, GroupReport, Heartbeat, HostCommand, Kind,
    NewEntity, PlayerArrival, PlayerLeave, ProcessStats, Reported, Seen, SenseAnswers, SenseQuery, SpawnReceipt,
    SpawnRequest, StreamKind, StreamMsg,
};
use worldmesh_core::reliable::{too_old, Handled, Target, Unconfirmed};
use worldmesh_core::subjects::{
    entity_subject, group_acks_subject, group_inbox_subject, group_senses_subject,
    random_process_id, spatial_inbox_subject, spatial_reports_subject, spawn_receipt_subject,
    ASSIGNMENTS, BROADCAST, DEBUG_REPORTS, GROUP_COMMANDS, HEARTBEATS, HOST_COMMANDS, PLAYER_LEAVES, SPAWNS,
    STATS,
};
use worldmesh_core::shutdown::Shutdown;
use worldmesh_core::{bus, stats, time};
use worldmesh_store::transactions::{Decision, Exchange, Transaction, Vote};
use worldmesh_store::{Change, SavedEntity, Saver, Store};

/// How long the old group keeps forwarding envelopes for an entity it handed off.
const FORWARD_FOR_MS: u64 = 1000;
/// An entity forgets spatial query results this old.
const SENSE_TTL_MS: u64 = 1000;
/// Ticks of position history kept per entity (for [`Me::position_at`]).
const TRAIL_TICKS: usize = 20;
/// An envelope gives up after being forwarded this many times.
const MAX_HOPS: u8 = 3;

/// A player's inputs not simulated yet: (tick, sub-step) -> (sequence number, input).
type Schedule = BTreeMap<(u64, u8), (u64, Vec<u8>)>;
/// Inputs due this tick: (sub-step, input).
type Due = Vec<(u8, Vec<u8>)>;

/// What one group did since its last stats report.
#[derive(Default)]
pub struct Counters {
    /// Actions delivered from this group, from another group; sent to other groups; forwarded.
    pub actions_local: u64,
    pub actions_received: u64,
    pub actions_sent: u64,
    pub actions_forwarded: u64,
    pub handoffs: u64,
    /// Sure envelopes (actions, handoffs) sent again, and given up on.
    pub resent: u64,
    pub lost: u64,
    /// Entities saved (and removals written).
    pub saved: u64,
    pub queries: u64,
    /// Time spent ticking: total and worst (microseconds), and how many ticks.
    pub tick_us_sum: u64,
    pub tick_us_max: u64,
    pub ticks: u64,
}

/// One entity's latest spatial query results: (tick of the positions, what it saw).
type SenseRound = (u64, Vec<Seen>);

struct Moved {
    owner: GroupId,
    previous_group: GroupId,
    until: u64,
    position: [f32; 3],
}

/// Area actions forwarded by a Spatial Layer Cell are still ordinary area deliveries.
fn forwarded_by_group(env: &Envelope) -> Option<GroupId> {
    (env.hops > 0 && !worldmesh_core::subjects::is_spatial_id(env.via)).then_some(env.via)
}

/// One Server Entity Group's world: its entities and everything in flight for them.
pub struct GroupWorld {
    pub group_id: GroupId,
    rules: Arc<Rules>,
    config: WorldConfig,
    /// Spatial Layer Cell owning each chunk. None until the first assignment arrives.
    owners: Option<Vec<GroupId>>,
    /// Spatial Layer Cells in use: every one gets a report every tick.
    spatial: Vec<GroupId>,
    /// Groups in use: each confirms an action sent to everyone.
    groups: Vec<GroupId>,
    term: u64,
    retired_groups: BTreeSet<GroupId>,
    /// The tick being simulated.
    now: u64,
    /// Entities simulated here. A BTreeMap so iteration order is deterministic.
    entities: BTreeMap<EntityId, Record>,
    schedule: BTreeMap<EntityId, Schedule>,
    /// Players who left. Block late spawns and loads, and finish a departure on an in-flight handoff.
    left: BTreeSet<EntityId>,
    /// Entities handed off recently. Envelopes for them are forwarded.
    moved: BTreeMap<EntityId, Moved>,
    /// Area and broadcast actions that arrived after a release, waiting for its confirmation.
    handoff_actions: Vec<Envelope>,
    forwarded_actions: Unconfirmed,
    forwarded_seen: Handled<(EntityId, u64)>,
    /// Each entity's latest spatial query results: (tick of the positions, what it saw).
    senses: BTreeMap<EntityId, SenseRound>,
    /// Questions asked this tick, sent with the reports.
    queries: Vec<SenseQuery>,
    /// Entities the orchestrator asked us to hand off: (entity, new group).
    releases: Vec<(EntityId, GroupId)>,
    /// Envelopes from the bus, delivered on the next step.
    inbox: Vec<Envelope>,
    /// Actions sent here to entities here: delivered on the next step too, exactly like ones
    /// from other groups, so which group an entity is in never changes timing.
    local_next: Vec<Envelope>,
    /// (subject, envelope) to publish after the tick.
    outbox: Vec<(String, Envelope)>,
    /// Sure actions our entities sent, until whoever got them confirms.
    sent: Unconfirmed,
    /// Handoffs, until the new group confirms the entity arrived.
    handing_off: Unconfirmed,
    /// Handoffs received lately: (entity, old group, its number), so a copy isn't taken twice.
    handoffs_seen: Handled<(EntityId, GroupId, u64)>,
    /// Confirmations to send after the tick, to each process that sent us something sure.
    acks: BTreeMap<AckTo, Acks>,
    /// With a store: check each saved entity once every this many ticks (None: not saving).
    save_every: Option<u64>,
    transactions: Transactions,
    /// Changes to write to the store.
    saves: Vec<Change>,
    /// Named sessions waiting for their final checkpoint to reach the store.
    departures: BTreeSet<EntityId>,
    /// Saved entities the orchestrator asked us to bring back, to read from the store.
    loads: Vec<EntityId>,
    /// The game's events this tick, and where.
    events: Vec<EventAt>,
    /// Entities the game spawned this tick, for the orchestrator to place.
    spawns: Vec<NewEntity>,
    bus_log: Vec<BusMsg>,
    pub counters: Counters,
}

impl GroupWorld {
    pub fn new(group_id: GroupId, rules: Arc<Rules>) -> Self {
        Self::at_tick(group_id, rules, 0)
    }

    /// An empty group whose last simulated tick is `now`.
    pub fn at_tick(group_id: GroupId, rules: Arc<Rules>, now: u64) -> Self {
        let config = rules.config;
        Self {
            group_id,
            rules,
            config,
            owners: None,
            spatial: Vec::new(),
            groups: Vec::new(),
            term: 0,
            retired_groups: BTreeSet::new(),
            now,
            entities: BTreeMap::new(),
            schedule: BTreeMap::new(),
            left: BTreeSet::new(),
            moved: BTreeMap::new(),
            handoff_actions: Vec::new(),
            forwarded_actions: Unconfirmed::default(),
            forwarded_seen: Handled::default(),
            senses: BTreeMap::new(),
            queries: Vec::new(),
            releases: Vec::new(),
            inbox: Vec::new(),
            local_next: Vec::new(),
            outbox: Vec::new(),
            sent: Unconfirmed::default(),
            handing_off: Unconfirmed::default(),
            handoffs_seen: Handled::default(),
            acks: BTreeMap::new(),
            save_every: None,
            transactions: Transactions::default(),
            saves: Vec::new(),
            departures: BTreeSet::new(),
            loads: Vec::new(),
            events: Vec::new(),
            spawns: Vec::new(),
            bus_log: Vec::new(),
            counters: Counters::default(),
        }
    }

    /// Save entities of saved kinds: check each once every `every_ticks` ticks (None: don't
    /// save). Changes are collected for [`GroupWorld::take_saves`].
    pub fn set_saving(&mut self, every_ticks: Option<u64>) {
        self.save_every = every_ticks.map(|t| t.max(1));
    }

    /// Enable transactions when groups share a transaction-capable store.
    pub fn enable_transactions(&mut self) {
        self.transactions.enabled = !self.rules.transactions.is_empty();
    }

    /// Capture work for the shared store without waiting on it on the simulation thread.
    pub fn transaction_exchange(&mut self, tick: u64) -> Option<Exchange> {
        self.transactions.enabled.then(|| {
            let votes = std::mem::take(&mut self.transactions.votes);
            let mut watching: BTreeSet<_> = self
                .transactions
                .prepared
                .values()
                .map(|p| p.proposal.clone())
                .chain(votes.iter().map(|v| v.proposal.clone()))
                .collect();
            let mut proposals = Vec::new();
            for tracked in self.entities.values().flat_map(|r| &r.meta.transactions) {
                watching.insert(tracked.proposal.id.clone());
                if !tracked.submitted {
                    proposals.push(tracked.proposal.clone());
                }
            }
            Exchange {
                tick,
                owned: self.entities.keys().copied().collect(),
                watching: watching.into_iter().collect(),
                proposals,
                votes,
            }
        })
    }

    /// A failed round can be sent again, even if the store already received it.
    pub fn retry_transaction_exchange(&mut self, mut exchange: Exchange) {
        exchange.votes.append(&mut self.transactions.votes);
        self.transactions.votes = exchange.votes;
    }

    /// Apply decisions before ordinary game code runs and prepare new proposals.
    pub fn receive_transactions(&mut self, entries: Vec<Transaction>, tick: u64) {
        self.now = tick;
        let mut deliveries = Vec::new();
        let mut leaving = Vec::new();
        for entry in &entries {
            let Some(outcome) = TransactionOutcome::ready(entry.decision, tick) else {
                continue;
            };
            let committed = outcome == TransactionOutcome::Committed;
            for &id in &entry.proposal.participants {
                if self
                    .transactions
                    .prepared
                    .get(&id)
                    .is_none_or(|p| p.proposal != entry.proposal.id)
                {
                    continue;
                }
                let prepared = self.transactions.prepared.remove(&id).expect("prepared");
                if let Some(change) = prepared.change.filter(|_| committed) {
                    let record = self.entities.get_mut(&id).expect("prepared entity");
                    record.entity = change;
                    record.meta.saved = content_hash(&record.entity);
                }
                if prepared.leave {
                    leaving.push(id);
                    deliveries.extend(
                        prepared
                            .deliveries
                            .into_iter()
                            .filter(|env| matches!(env.kind, Kind::Session { .. }))
                            .map(|env| (id, env)),
                    );
                } else {
                    deliveries.extend(prepared.deliveries.into_iter().map(|env| (id, env)));
                }
            }
        }
        deliveries.sort_by_key(|(_, env)| (env.from.tick, env.from.id, env.seq));
        for (id, env) in deliveries {
            self.apply_delivery(id, &env, tick);
        }
        for id in leaving {
            self.leave(id);
        }
        for entry in &entries {
            self.notify_transaction_result(entry, tick);
        }
        for entry in entries {
            if entry.decision == Decision::Pending && tick < entry.proposal.expires {
                self.prepare_transaction(entry, tick);
            }
        }
    }

    fn notify_transaction_result(&mut self, entry: &Transaction, tick: u64) {
        let proposal = &entry.proposal;
        let proposer = proposal.participants[0];
        let Some(record) = self.entities.get_mut(&proposer) else {
            return;
        };
        let Some(index) = record
            .meta
            .transactions
            .iter()
            .position(|p| p.proposal.id == proposal.id)
        else {
            return;
        };
        record.meta.transactions[index].submitted = true;
        let Some(outcome) = TransactionOutcome::ready(entry.decision, tick) else {
            return;
        };
        if self.transactions.prepared.contains_key(&proposer) {
            return;
        }
        record.meta.transactions.remove(index);
        let handler = self
            .rules
            .transactions
            .get(proposal.name.as_str())
            .and_then(|handlers| handlers.result.clone());
        if let Some(handler) = handler {
            let context = TransactionContext {
                proposer,
                participants: &proposal.participants,
            };
            self.with_me(proposer, tick, 0, &[], |me| {
                handler(me, &proposal.body, outcome, &context)
            });
        }
    }

    fn prepare_transaction(&mut self, entry: Transaction, tick: u64) {
        let proposal = &entry.proposal;
        let context = TransactionContext {
            proposer: proposal.participants[0],
            participants: &proposal.participants,
        };
        for &id in &proposal.participants {
            let Some(record) = self.entities.get(&id) else {
                continue;
            };
            if self.transactions.prepared.contains_key(&id) {
                continue;
            }
            // The previous owner can still be publishing its writes from that tick.
            let prepared_at = tick.max(record.meta.last_tick);
            let mut change = record.entity.clone();
            let saved = (!entry.prepared(id) && self.rules.kind_saved(change.kind))
                .then(|| self.rules.transactions.get(proposal.name.as_str()))
                .flatten()
                .filter(|handlers| {
                    (handlers.prepare)(&mut Participant(&mut change), &proposal.body, &context)
                })
                .and_then(|_| self.rules.to_saved(&change, prepared_at));
            self.transactions.prepared.insert(
                id,
                Prepared {
                    proposal: proposal.id.clone(),
                    change: saved.as_ref().map(|_| change),
                    leave: false,
                    deliveries: Vec::new(),
                },
            );
            self.transactions.votes.push(Vote {
                proposal: proposal.id.clone(),
                participant: id,
                change: saved,
            });
        }
    }

    pub fn set_assignment(&mut self, assignment: &Assignment) {
        self.owners = Some(assignment.owners.clone());
        self.spatial = assignment.spatial.clone();
        self.groups = assignment.groups.clone();
        self.groups
            .extend(assignment.draining_groups.iter().copied());
        self.groups.sort_unstable();
        self.groups.dedup();
        self.term = assignment.term;
        self.retired_groups = assignment.retired_groups.iter().copied().collect();
        self.releases
            .retain(|(_, to)| !self.retired_groups.contains(to));
        self.handing_off
            .retain_confirmers(|id| !self.retired_groups.contains(&id));
        // A draining group or cell can still confirm work it received before the switch.
        self.sent
            .retain_confirmers(|id| !self.retired_groups.contains(&id));
        self.forwarded_actions
            .retain_confirmers(|id| !self.retired_groups.contains(&id));
    }

    /// The Spatial Layer Cell whose area contains the point.
    fn spatial_at(&self, point: [f32; 3]) -> Option<GroupId> {
        self.owners
            .as_ref()
            .and_then(|o| o.get(self.config.chunk_at_3d(point)).copied())
            .filter(|&s| s != 0)
    }

    /// Every Spatial Layer Cell whose area the circle touches.
    fn spatial_in_radius(&self, center: [f32; 3], r: f32) -> BTreeSet<GroupId> {
        let Some(owners) = &self.owners else {
            return BTreeSet::new();
        };
        self.config
            .chunks_in_sphere(center, r)
            .into_iter()
            .filter_map(|i| owners.get(i).copied())
            .filter(|&s| s != 0)
            .collect()
    }

    /// Entity subjects this group must listen to: what it simulates, plus what it handed off
    /// recently (to forward strays).
    pub fn listening_entities(&self) -> BTreeSet<EntityId> {
        self.entities
            .keys()
            .chain(self.moved.keys())
            .copied()
            .collect()
    }

    pub fn entity_count(&self) -> usize {
        self.entities.len()
    }

    /// Every entity this group simulates.
    pub fn entities(&self) -> impl Iterator<Item = &Entity> {
        self.entities.values().map(|r| &r.entity)
    }

    /// An entity simulated here (for tests and tools).
    pub fn entity(&self, id: EntityId) -> Option<&Entity> {
        self.entities.get(&id).map(|r| &r.entity)
    }

    /// A command from the orchestrator (or, for leaves, the gateway).
    pub fn command(&mut self, cmd: GroupCommand) {
        if (cmd.term != 0 && cmd.term < self.term) || cmd.to.is_some_and(|to| to != self.group_id) {
            return;
        }
        match cmd.kind {
            GroupCommandKind::Spawn { entities } => {
                for n in entities {
                    if self.left.contains(&n.id)
                        || self.entities.contains_key(&n.id)
                        || self.moved.contains_key(&n.id)
                    {
                        continue;
                    }
                    let Some(mut entity) =
                        self.rules
                            .new_entity_3d(n.id, [n.x, n.y, n.z], n.player, n.kind, &n.parts)
                    else {
                        tracing::warn!(
                            id = n.id,
                            kind = n.kind,
                            "couldn't create an entity (unknown kind or component)"
                        );
                        continue;
                    };
                    if n.player {
                        entity.character = n.character.map(|c| worldmesh_store::Character {
                            account: c.account,
                            started_ms: c.started_ms,
                        });
                        info!(id = n.id, x = n.x, y = n.y, z = n.z, "player joined");
                    }
                    self.entities.insert(
                        n.id,
                        Record {
                            entity,
                            meta: Meta::default(),
                        },
                    );
                    if !self.rules.lifecycle.is_empty() {
                        self.with_me(n.id, self.now, 0, &[], |me| {
                            me.lifecycle(Lifecycle::Spawn);
                            if me.player {
                                me.lifecycle(Lifecycle::Join);
                            }
                        });
                    }
                }
            }
            GroupCommandKind::Release { moves } => {
                for (id, to) in moves {
                    let queued = self.releases.iter().any(|(r, _)| *r == id);
                    if to != self.group_id
                        && !self.retired_groups.contains(&to)
                        && self.entities.contains_key(&id)
                        && !queued
                    {
                        self.releases.push((id, to));
                    }
                }
            }
            GroupCommandKind::Leave { id } => {
                if let Some(prepared) = self.transactions.prepared.get_mut(&id) {
                    prepared.leave = true;
                } else {
                    self.leave(id);
                }
            }
            GroupCommandKind::Load { ids } => self.loads.extend(ids),
        }
    }

    fn leave(&mut self, id: EntityId) {
        if let Some(mut record) = self.entities.remove(&id) {
            let tick = self.now.max(record.meta.last_tick.saturating_add(1));
            let (_, requests) = self.call_record(&mut record, tick, 0, &[], |me| {
                if me.player {
                    me.lifecycle(Lifecycle::Leave);
                }
                me.despawn();
            });
            self.carry_out(requests);
            let entity = &record.entity;
            if self.save_every.is_some() && self.rules.kind_saved(entity.kind) {
                if entity.character.is_some() {
                    self.departures.insert(id);
                }
                if let Some(saved) = (record.meta.saved != content_hash(entity))
                    .then(|| self.rules.to_saved(entity, tick))
                    .flatten()
                {
                    self.saves.push(Change::Save(saved));
                    self.counters.saved += 1;
                }
            }
            info!(id, "player left");
        }
        self.schedule.remove(&id);
        self.senses.remove(&id);
        self.releases.retain(|(r, _)| *r != id);
        self.left.insert(id);
    }

    /// Saved entities to read from the store (the orchestrator asked us to bring them back),
    /// for [`GroupWorld::restore`].
    pub fn take_loads(&mut self) -> Vec<EntityId> {
        let mut ids = std::mem::take(&mut self.loads);
        ids.retain(|id| !self.entities.contains_key(id) && !self.left.contains(id));
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Bring saved entities back, as of tick `tick` (they're simulated from the next one).
    /// Ones already here are skipped. Returns how many came back.
    pub fn restore(&mut self, saved: Vec<SavedEntity>, tick: u64) -> usize {
        let mut n = 0;
        for s in saved {
            if self.left.contains(&s.id) || self.entities.contains_key(&s.id) {
                continue;
            }
            let entity = match self.rules.from_saved(&s) {
                Ok(entity) => entity,
                Err(why) => {
                    warn!(id = s.id, why, "a saved entity couldn't be brought back");
                    continue;
                }
            };
            let meta = Meta {
                last_tick: tick.max(s.tick),
                checkpoint_tick: s.tick,
                // Above any number it used before it was saved, so receivers that still
                // remember its old envelopes never mistake a new one for a copy.
                seq: time::world_ms() << 20,
                saved: content_hash(&entity),
                ..Meta::default()
            };
            self.moved.remove(&s.id);
            self.entities.insert(s.id, Record { entity, meta });
            n += 1;
        }
        n
    }

    /// Changes to write to the store: (saved entity, or removal).
    pub fn take_saves(&mut self) -> Vec<Change> {
        std::mem::take(&mut self.saves)
    }

    /// Queue a save for each entity of a saved kind that's due a check and changed since it
    /// was last saved. A player's entity counts: whether players are saved is the game's
    /// choice, made by marking their kind `saved()`, like any other kind.
    fn check_saves(&mut self, tick: u64) {
        let Some(every) = self.save_every else {
            return;
        };
        if !self.rules.saves_anything() {
            return;
        }
        let rules = self.rules.clone();
        for (&id, r) in self.entities.iter_mut() {
            if !rules.kind_saved(r.entity.kind) || self.transactions.prepared.contains_key(&id) {
                continue;
            }
            // Never saved: now. Otherwise once a period, each entity on its own tick.
            let due = r.meta.saved == 0
                || worldmesh_core::codec::splitmix64(u64::from(id)) % every == tick % every;
            if !due {
                continue;
            }
            let hash = content_hash(&r.entity);
            if hash == r.meta.saved {
                continue;
            }
            if let Some(saved) = rules.to_saved(&r.entity, tick) {
                self.saves.push(Change::Save(saved));
                r.meta.saved = hash;
                self.counters.saved += 1;
            }
        }
    }

    /// An envelope from the bus (an entity subject, this group's inbox, or the broadcast).
    pub fn receive(&mut self, env: Envelope) {
        let kind = match (&env.kind, env.to) {
            _ if env.resends > 0 => BusKind::Resend,
            _ if env.hops > 0 => BusKind::Forward,
            (Kind::Handoff { .. }, _) => BusKind::Handoff,
            (Kind::Input { .. }, _) => BusKind::Input,
            (Kind::Command { .. } | Kind::Session { .. }, _) => BusKind::Command,
            (Kind::Action { .. }, Address::Area { .. }) => BusKind::Area,
            (Kind::Action { .. }, Address::Everyone) => BusKind::Broadcast,
            (Kind::Action { .. }, _) => BusKind::Action,
        };
        self.bus_log.push(BusMsg {
            from: env.via,
            to: self.group_id,
            kind,
            trace: env.trace,
        });
        match env.kind {
            // Inputs are scheduled right away: they say exactly which tick they belong to.
            Kind::Input {
                at_tick,
                sub,
                ref input,
            } => {
                if let Address::Entity { id } = env.to {
                    if let Some(record) = self.entities.get(&id) {
                        if env.from.tick >= record.meta.checkpoint_tick {
                            let input = input.clone();
                            self.schedule_input(id, at_tick, sub, env.seq, input);
                        }
                        self.confirm(&env);
                    } else {
                        self.forward(id, env);
                    }
                }
            }
            Kind::Handoff { ref entity } => {
                let key = (env.from.id, env.from.group, env.seq);
                if !self.retired_groups.contains(&env.from.group)
                    && self.handoffs_seen.first(key, self.now.max(env.from.tick))
                {
                    let bytes = entity.clone();
                    self.receive_handoff(&bytes, env.from.group);
                }
                // A copy (ours got lost, or the confirmation did) is confirmed again.
                if let Some(to) = env.ack {
                    let acks = self.acks.entry(to).or_default();
                    acks.handoffs.push(env.key());
                }
            }
            Kind::Command { .. } | Kind::Action { .. } | Kind::Session { .. } => {
                self.inbox.push(env);
            }
        }
    }

    /// Takes effect at that sub-step of `at_tick`, or at the start of the next tick if that
    /// tick has already been simulated. Of two inputs for the same moment, the later-sent wins,
    /// and one sent before an input already applied is dropped: it would undo a newer one.
    fn schedule_input(&mut self, id: EntityId, at_tick: u64, sub: u8, seq: u64, input: Vec<u8>) {
        if self
            .entities
            .get(&id)
            .is_some_and(|r| seq <= r.meta.input_seq.max(r.meta.session_seq))
        {
            return;
        }
        let key = (
            at_tick,
            sub.min(self.config.input_substeps.saturating_sub(1)),
        );
        let entry = self.schedule.entry(id).or_default();
        if entry.get(&key).is_none_or(|(s, _)| seq >= *s) {
            entry.insert(key, (seq, input));
        }
    }

    fn receive_handoff(&mut self, bytes: &[u8], previous_group: GroupId) {
        let Some(mut record) = Record::decode(&self.rules, bytes) else {
            return;
        };
        let id = record.entity.id;
        if self
            .entities
            .get(&id)
            .is_some_and(|current| current.meta.last_tick >= record.meta.last_tick)
        {
            return;
        }
        if self.left.contains(&id) {
            // The leave reached us before the record did. Use the arriving owner state
            // for cleanup without starting to simulate that player here.
            if record.entity.player && !too_old(record.meta.last_tick, self.now) {
                self.entities.insert(id, record);
                self.leave(id);
            }
            return;
        }
        for (at_tick, sub, seq, input) in std::mem::take(&mut record.meta.pending) {
            self.schedule_input(id, at_tick, sub, seq, input.into_vec());
        }
        self.moved.remove(&id);
        record.meta.previous_group = previous_group;
        let tick = self.now.max(record.meta.last_tick);
        self.entities.insert(id, record);
        if !self.rules.lifecycle.is_empty() {
            self.with_me(id, tick, 0, &[], |me| {
                me.lifecycle(Lifecycle::Handoff {
                    from: previous_group,
                });
            });
        }
    }

    /// Confirmations from a process we sent sure envelopes to.
    pub fn receive_acks(&mut self, acks: Acks) {
        for key in acks.envelopes {
            self.sent.confirm(acks.by, key);
            self.forwarded_actions.confirm(acks.by, key);
        }
        for key in acks.handoffs {
            self.handing_off.confirm(acks.by, key);
        }
    }

    /// Answers from a Spatial Layer Cell. A circle crossing two cells' areas gets two answers
    /// for the same tick; they add up.
    pub fn receive_senses(&mut self, answers: SenseAnswers) {
        for answer in answers.answers {
            if !self.entities.contains_key(&answer.id) {
                continue;
            }
            let seen = answer.seen;
            let entry = self.senses.entry(answer.id).or_insert((0, Vec::new()));
            if answers.tick > entry.0 {
                *entry = (answers.tick, seen);
            } else if answers.tick == entry.0 {
                // Cells answer about disjoint areas, so duplicates are rare (an entity mid-way
                // between owners); skip them without comparing every pair.
                let known: BTreeSet<EntityId> = entry.1.iter().map(|o| o.id).collect();
                entry
                    .1
                    .extend(seen.into_iter().filter(|s| !known.contains(&s.id)));
            }
        }
    }

    /// Every player's inputs due during `tick`, in order. Inputs meant for ticks already
    /// simulated (they arrived late) take effect at the start of this one.
    fn take_due_inputs(&mut self, tick: u64) -> BTreeMap<EntityId, Due> {
        let mut due = BTreeMap::new();
        for (&id, inputs) in self.schedule.iter_mut() {
            if self.transactions.prepared.contains_key(&id) {
                continue;
            }
            let later = inputs.split_off(&(tick + 1, 0));
            let now = std::mem::replace(inputs, later);
            let Some(record) = self.entities.get_mut(&id) else {
                continue;
            };
            let applied = record.meta.input_seq;
            let mut newest = applied;
            let list: Due = now
                .into_iter()
                .filter_map(|((at, sub), (seq, bytes))| {
                    // Keep the order of scheduled sub-steps within one connection. Once a
                    // newer connection has applied an input, skip the old owner's pending inputs.
                    if seq <= applied.max(record.meta.session_seq)
                        || (record.entity.character.is_some() && seq >> 32 < newest >> 32)
                    {
                        return None;
                    }
                    newest = newest.max(seq);
                    Some((if at < tick { 0 } else { sub }, bytes))
                })
                .collect();
            record.meta.input_seq = newest;
            if !list.is_empty() {
                due.insert(id, list);
            }
        }
        self.schedule.retain(|_, inputs| !inputs.is_empty());
        due
    }

    /// Advance to world tick `tick`.
    pub fn step(&mut self, tick: u64) {
        self.now = tick;
        self.deliver_envelopes(tick);
        self.forward_handoff_actions(tick);
        self.tick_entities(tick);
        self.resend(tick);
        self.check_saves(tick);
        // Keep forwarding for a handed-off entity until its new group confirms it, and a
        // while after.
        let (handing_off, forward_for) = (&self.handing_off, time::ticks_in(FORWARD_FOR_MS));
        self.moved.retain(|&id, moved| {
            if handing_off.any_from(id) {
                moved.until = moved.until.max(tick + forward_for);
            }
            moved.until >= tick
        });
        let ttl = time::ticks_in(SENSE_TTL_MS);
        self.senses.retain(|_, (t, _)| *t + ttl >= tick);
    }

    /// Send again what wasn't confirmed in time; give up on what's been waiting too long.
    fn resend(&mut self, tick: u64) {
        let due = self.sent.due(tick);
        self.outbox.extend(due.resend);
        for env in due.lost {
            debug!(
                from = env.from.id,
                seq = env.seq,
                "a sure action was never confirmed"
            );
        }
        let due = self.forwarded_actions.due(tick);
        self.outbox.extend(due.resend);
        for env in due.lost {
            debug!(
                from = env.from.id,
                seq = env.seq,
                "a forwarded area action was never confirmed"
            );
        }
        let due = self.handing_off.due(tick);
        self.outbox.extend(due.resend);
        for env in due.lost {
            warn!(
                id = env.from.id,
                to = ?env.to,
                "a handoff was never confirmed: the entity may be lost"
            );
        }
    }

    /// Run `f` on entity `id` with a [`Me`] for it, then carry out what game code asked for.
    /// False if the entity isn't here (or was despawned).
    fn with_me(
        &mut self,
        id: EntityId,
        tick: u64,
        trace: u64,
        inputs: &[(u8, Vec<u8>)],
        f: impl FnOnce(&mut Me<'_>),
    ) -> bool {
        let Some(mut record) = self.entities.remove(&id) else {
            return false;
        };
        let (despawned, requests) = self.call_record(&mut record, tick, trace, inputs, f);
        if despawned {
            self.schedule.remove(&id);
            self.senses.remove(&id);
            self.releases.retain(|(r, _)| *r != id);
            // Saved before: mark it removed, so it doesn't come back.
            if self.save_every.is_some() && record.meta.saved != 0 {
                self.saves.push(Change::Remove { id, tick });
                self.counters.saved += 1;
            }
        } else {
            self.entities.insert(id, record);
        }
        self.carry_out(requests);
        !despawned
    }

    fn call_record(
        &self,
        record: &mut Record,
        tick: u64,
        trace: u64,
        inputs: &[(u8, Vec<u8>)],
        f: impl FnOnce(&mut Me<'_>),
    ) -> (bool, Requests) {
        let mut requests = Requests::default();
        let mut despawned = false;
        {
            let sensed: &[Seen] = match self.senses.get(&record.entity.id) {
                Some((_, s)) => s,
                None => &[],
            };
            let Record { entity, meta } = record;
            let mut me = Me {
                rules: &self.rules,
                entity,
                meta,
                tick,
                group: self.group_id,
                trace,
                others: &self.entities,
                sensed,
                inputs,
                requests: &mut requests,
                despawned: &mut despawned,
                transactions_enabled: self.transactions.enabled,
            };
            f(&mut me);
            if me.despawned() {
                me.lifecycle(Lifecycle::Despawn);
            }
        }
        (despawned, requests)
    }

    /// What game code asked for during a callback.
    fn carry_out(&mut self, requests: Requests) {
        for env in requests.envelopes {
            self.route(env);
        }
        self.events.extend(requests.events);
        self.spawns.extend(requests.spawns);
        self.counters.queries += requests.queries.len() as u64;
        self.queries.extend(requests.queries);
    }

    /// Every entity simulates this tick once: each stage's systems run for every entity before
    /// the next stage starts, with its player's inputs due this tick. An entity that arrived by
    /// handoff already simulated for this tick (the previous group finished it first) is not
    /// simulated again.
    fn tick_entities(&mut self, tick: u64) {
        let mut due = self.take_due_inputs(tick);
        let ids: Vec<EntityId> = self
            .entities
            .iter()
            .filter(|(id, r)| {
                r.meta.last_tick < tick && !self.transactions.prepared.contains_key(id)
            })
            .map(|(&id, _)| id)
            .collect();
        let rules = self.rules.clone();
        for stage in &rules.systems {
            for &id in &ids {
                let inputs = due.get(&id).map(Vec::as_slice).unwrap_or(&[]);
                for (only, system) in stage {
                    let Some(record) = self.entities.get(&id) else {
                        break;
                    }; // despawned meanwhile
                    if only.is_some_and(|t| !record.entity.has_type(t)) {
                        continue;
                    }
                    self.with_me(id, tick, 0, inputs, |me| system(me));
                }
            }
        }
        for id in ids {
            due.remove(&id);
            let Some(record) = self.entities.get_mut(&id) else {
                continue;
            };
            record.meta.last_tick = tick;
            record.meta.trail.push((tick, record.entity.position()));
            if record.meta.trail.len() > TRAIL_TICKS {
                record.meta.trail.remove(0);
            }
        }
    }

    // ---- The router ----

    /// Deliver an envelope to whoever owns its address. Anything for this group waits for the
    /// next step, exactly like envelopes from other groups.
    fn route(&mut self, env: Envelope) {
        // A sure envelope is kept until whoever must confirm it does.
        let sure = env.ack.is_some();
        let now = self.now;
        match env.to {
            Address::Entity { id } => {
                if sure {
                    self.sent.track(&env, vec![Target::entity(id)], now);
                }
                if self.entities.contains_key(&id) {
                    self.local_next.push(env);
                } else {
                    self.counters.actions_sent += 1;
                    self.outbox.push((entity_subject(id), env));
                }
            }
            // Even our own entities in the circle hear about it through the spatial layer:
            // only it knows who stands there.
            Address::Area { x, y, z, r } => {
                let cells = self.spatial_in_radius([x, y, z], r);
                if sure {
                    let targets = cells.iter().map(|&c| Target::inbox(c)).collect();
                    self.sent.track(&env, targets, now);
                }
                for spatial in cells {
                    self.counters.actions_sent += 1;
                    self.outbox
                        .push((spatial_inbox_subject(spatial), env.clone()));
                }
            }
            Address::Everyone => {
                if sure {
                    let targets = self.groups.iter().map(|&g| Target::inbox(g)).collect();
                    self.sent.track(&env, targets, now);
                }
                self.counters.actions_sent += 1;
                self.outbox.push((BROADCAST.to_string(), env));
            }
            Address::Group { id } => self.outbox.push((group_inbox_subject(id), env)),
        }
    }

    /// Note that a sure envelope reached its entity (or area, or everyone here), to confirm
    /// after the tick. Copies are confirmed too: the earlier confirmation may have been lost.
    fn confirm(&mut self, env: &Envelope) {
        match env.ack {
            None => {}
            // Sent by one of our own entities: nothing to send.
            Some(AckTo::Group(g)) if g == self.group_id => self.sent.confirm(g, env.key()),
            Some(to) => self.acks.entry(to).or_default().envelopes.push(env.key()),
        }
    }

    /// An envelope for an entity that isn't here: pass it to the new group if it just left.
    fn forward(&mut self, id: EntityId, mut env: Envelope) {
        let Some(moved) = self.moved.get(&id) else {
            return;
        }; // gone for good
        if env.hops >= MAX_HOPS {
            return;
        }
        self.counters.actions_forwarded += 1;
        env.hops += 1;
        env.via = self.group_id;
        self.outbox.push((group_inbox_subject(moved.owner), env));
    }

    fn moved_targets(&self, env: &Envelope) -> impl Iterator<Item = (EntityId, GroupId)> + '_ {
        let to = env.to;
        let sender = env.from.id;
        let forwarded_from = forwarded_by_group(env);
        self.moved.iter().filter_map(move |(&id, moved)| {
            let inside = match to {
                Address::Area { x, y, z, r } => {
                    id != sender && self.config.distance([x, y, z], moved.position) <= r
                }
                Address::Everyone => true,
                _ => false,
            };
            (inside
                && !self.retired_groups.contains(&moved.owner)
                && forwarded_from.is_none_or(|from| moved.previous_group == from))
            .then_some((id, moved.owner))
        })
    }

    fn queue_handoff_action(&mut self, env: Envelope, tick: u64) {
        if env.hops < MAX_HOPS
            && self.moved_targets(&env).next().is_some()
            && (env.ack.is_none() || self.forwarded_seen.first(env.key(), tick))
        {
            self.handoff_actions.push(env);
        }
    }

    fn forward_handoff_actions(&mut self, tick: u64) {
        for mut env in std::mem::take(&mut self.handoff_actions) {
            let mut owners = BTreeSet::new();
            let mut waiting = false;
            for (id, owner) in self.moved_targets(&env) {
                owners.insert(owner);
                waiting |= self.handing_off.any_from(id);
            }
            if waiting && !too_old(env.from.tick, tick) {
                // A receiver that has not taken the record yet could confirm the area
                // action without applying it to that entity.
                self.handoff_actions.push(env);
                continue;
            }
            env.via = self.group_id;
            env.hops += 1;
            if env.ack.is_some() {
                env.ack = Some(AckTo::Group(self.group_id));
                env.resends = 0;
                let targets = owners.iter().map(|&g| Target::inbox(g)).collect();
                self.forwarded_actions.track(&env, targets, tick);
            }
            self.counters.actions_forwarded += owners.len() as u64;
            for owner in owners {
                self.outbox.push((group_inbox_subject(owner), env.clone()));
            }
        }
    }

    /// Envelopes arrived since last tick, in a fixed order: (tick sent, sender, number).
    /// Anything sent on this tick or later waits: groups tick independently, so another group's
    /// tick-N action can arrive before we run tick N, and it must still land on N + 1.
    fn deliver_envelopes(&mut self, tick: u64) {
        let mut envs = std::mem::take(&mut self.inbox);
        envs.append(&mut self.local_next);
        let (mut envs, later): (Vec<_>, Vec<_>) =
            envs.into_iter().partition(|e| e.from.tick < tick);
        self.inbox = later;
        envs.sort_by_key(|e| (e.from.tick, e.from.id, e.seq));
        for env in envs {
            // A sure envelope sent so long ago that we can't tell whether a copy already
            // landed: confirmed (where it's for us) but not applied.
            let stale = env.ack.is_some() && too_old(env.from.tick, tick);
            match (&env.to, &env.kind) {
                (
                    &Address::Entity { id },
                    Kind::Command { .. } | Kind::Action { .. } | Kind::Session { .. },
                ) => {
                    if !self.entities.contains_key(&id) {
                        self.forward(id, env);
                        continue;
                    }
                    self.confirm(&env);
                    if !stale && (matches!(env.kind, Kind::Action { .. }) || env.from.id == id) {
                        self.deliver_to(id, &env, tick);
                    }
                }
                (&Address::Area { x, y, z, r }, Kind::Action { .. }) => {
                    self.confirm(&env);
                    if stale {
                        continue;
                    }
                    let inside: Vec<EntityId> = self
                        .entities
                        .values()
                        .filter(|rec| {
                            rec.entity.id != env.from.id
                                && forwarded_by_group(&env)
                                    .is_none_or(|from| rec.meta.previous_group == from)
                                && self.config.distance([x, y, z], rec.entity.position()) <= r
                        })
                        .map(|rec| rec.entity.id)
                        .collect();
                    for id in inside {
                        self.deliver_to(id, &env, tick);
                    }
                    self.queue_handoff_action(env, tick);
                }
                (Address::Everyone, Kind::Action { .. }) => {
                    self.confirm(&env);
                    if stale {
                        continue;
                    }
                    let ids: Vec<EntityId> = self
                        .entities
                        .iter()
                        .filter(|(_, rec)| {
                            forwarded_by_group(&env)
                                .is_none_or(|from| rec.meta.previous_group == from)
                        })
                        .map(|(&id, _)| id)
                        .collect();
                    for id in ids {
                        self.deliver_to(id, &env, tick);
                    }
                    self.queue_handoff_action(env, tick);
                }
                _ => {}
            }
        }
    }

    fn deliver_to(&mut self, id: EntityId, env: &Envelope, tick: u64) {
        // A gateway can attach while the group is still reading the character. The store
        // advances the checkpoint tick during that read. Session generations, rather than
        // that tick or the action replay filter, determine which notices are still due.
        if !matches!(env.kind, Kind::Session { .. })
            && !self.first_delivery(id, &env.from, env.seq, tick)
        {
            return;
        }
        if let Some(prepared) = self.transactions.prepared.get_mut(&id) {
            prepared.deliveries.push(env.clone());
        } else {
            self.apply_delivery(id, env, tick);
        }
    }

    fn apply_delivery(&mut self, id: EntityId, env: &Envelope, tick: u64) {
        match &env.kind {
            Kind::Session { arrival, connected } => {
                let Some(record) = self.entities.get_mut(&id) else {
                    return;
                };
                let previous = record.meta.session_seq;
                if !record.entity.player || env.from.group != 0 || env.seq <= previous {
                    return;
                }
                record.meta.session_seq = env.seq;
                self.with_me(id, tick, 0, &[], |me| {
                    // A disconnect can overtake its own attach on a lossy bus. Carry the
                    // arrival kind so both callbacks can still run in order.
                    if env.seq >> 32 > previous >> 32 {
                        match arrival {
                            PlayerArrival::Spawned => {}
                            PlayerArrival::Restored => me.lifecycle(Lifecycle::Join),
                            PlayerArrival::Resumed => me.lifecycle(Lifecycle::Resume),
                        }
                    }
                    if !connected {
                        me.lifecycle(Lifecycle::Disconnect);
                    }
                });
            }
            Kind::Command { msg, body } => {
                let rules = self.rules.clone();
                let Some(info) = rules.message(*msg) else {
                    return;
                };
                let Some(command) = (info.decode)(body) else {
                    return;
                };
                self.with_me(id, tick, env.trace, &[], |me| {
                    for handler in &info.commands {
                        if me.despawned() {
                            break;
                        }
                        handler(me, &*command);
                    }
                });
            }
            Kind::Action { msg, body } => {
                self.count_delivery(&env.from);
                let from = Incoming {
                    from: env.from,
                    area: match env.to {
                        Address::Area { x, y, r, .. } => Some((x, y, r)),
                        _ => None,
                    },
                    area_z: match env.to {
                        Address::Area { z, .. } => z,
                        _ => 0.0,
                    },
                    everyone: matches!(env.to, Address::Everyone),
                    forwarded: env.hops > 0,
                    trace: env.trace,
                };
                self.act(id, tick, *msg, body, &from);
            }
            _ => {}
        }
    }

    /// Run every handler registered for action `msg` on entity `id`, in order.
    fn act(&mut self, id: EntityId, tick: u64, msg: u16, body: &[u8], from: &Incoming) {
        let rules = self.rules.clone();
        let Some(info) = rules.message(msg) else {
            return;
        };
        let Some(action) = (info.decode)(body) else {
            return;
        };
        self.with_me(id, tick, from.trace, &[], |me| {
            for handler in &info.actions {
                if me.despawned() {
                    break;
                }
                handler(me, &*action, from);
            }
        });
    }

    fn count_delivery(&mut self, from: &Facts) {
        if from.group == self.group_id {
            self.counters.actions_local += 1;
        } else {
            self.counters.actions_received += 1;
        }
    }

    /// Record who sent it on the entity; false if it was already delivered.
    fn first_delivery(&mut self, id: EntityId, from: &Facts, seq: u64, tick: u64) -> bool {
        let Some(record) = self.entities.get_mut(&id) else {
            return false;
        };
        from.tick >= record.meta.checkpoint_tick
            && record
                .meta
                .recent
                .first((from.id, seq, from.group == 0), tick)
    }

    // ---- What goes out after a tick ----

    /// Envelopes to publish: (subject, envelope).
    pub fn take_outbox(&mut self) -> Vec<(String, Envelope)> {
        std::mem::take(&mut self.outbox)
    }

    /// Confirmations to publish: (subject, confirmations), one per process that sent us
    /// something sure this tick.
    pub fn take_acks(&mut self) -> Vec<(String, Acks)> {
        let by = self.group_id;
        std::mem::take(&mut self.acks)
            .into_iter()
            .map(|(to, acks)| (to.subject(), Acks { by, ..acks }))
            .collect()
    }

    /// Sure actions and handoffs still waiting for a confirmation.
    pub fn unconfirmed(&self) -> usize {
        self.sent.len()
            + self.handing_off.len()
            + self.forwarded_actions.len()
            + self.handoff_actions.len()
    }

    /// Entities the game spawned, for the orchestrator to place.
    pub fn take_spawns(&mut self) -> Vec<NewEntity> {
        std::mem::take(&mut self.spawns)
    }

    /// One report per Spatial Layer Cell in use (empty ones too, so each knows we're done):
    /// our entities in its area, our questions touching it, what happened in it.
    pub fn take_reports(&mut self, tick: u64) -> Vec<(GroupId, GroupReport)> {
        let group = self.group_id;
        let mut reports: BTreeMap<GroupId, GroupReport> = self
            .spatial
            .iter()
            .map(|&s| {
                (
                    s,
                    GroupReport {
                        group,
                        tick,
                        entities: Vec::new(),
                        queries: Vec::new(),
                        events: Vec::new(),
                    },
                )
            })
            .collect();
        for record in self.entities.values() {
            let e = &record.entity;
            let Some(report) = self
                .spatial_at(e.position())
                .and_then(|s| reports.get_mut(&s))
            else {
                continue;
            };
            let Some(parts) = self.rules.encode(e.components.iter(), true) else {
                continue;
            };
            report.entities.push(Reported {
                id: e.id,
                x: e.x,
                y: e.y,
                z: e.z,
                player: e.player,
                kind: e.kind,
                parts,
            });
        }
        for q in std::mem::take(&mut self.queries) {
            for s in self.spatial_in_radius([q.x, q.y, q.z], q.r) {
                if let Some(report) = reports.get_mut(&s) {
                    report.queries.push(q.clone());
                }
            }
        }
        for ev in std::mem::take(&mut self.events) {
            if let Some(report) = self
                .spatial_at([ev.x, ev.y, ev.z])
                .and_then(|s| reports.get_mut(&s))
            {
                report.events.push(ev);
            }
        }
        reports.into_iter().collect()
    }

    /// Remove and return the handoff envelope for every entity the orchestrator asked us to
    /// release. Its pending inputs go with it; we keep listening a while to forward strays, and
    /// keep the envelope to send again until the new group confirms it.
    pub fn take_releases(&mut self, tick: u64) -> Vec<(GroupId, Envelope)> {
        let mut out = Vec::new();
        for (id, to) in std::mem::take(&mut self.releases) {
            if self.transactions.prepared.contains_key(&id) {
                self.releases.push((id, to));
                continue;
            }
            let Some(mut record) = self.entities.remove(&id) else {
                continue;
            };
            if let Some(schedule) = self.schedule.remove(&id) {
                record.meta.pending = schedule
                    .into_iter()
                    .map(|((t, sub), (seq, input))| {
                        (t, sub, seq, serde_bytes::ByteBuf::from(input))
                    })
                    .collect();
            }
            self.senses.remove(&id);
            self.counters.handoffs += 1;
            let e = &record.entity;
            self.moved.insert(
                id,
                Moved {
                    owner: to,
                    previous_group: record.meta.previous_group,
                    until: tick + time::ticks_in(FORWARD_FOR_MS),
                    position: e.position(),
                },
            );
            let from = Facts {
                id,
                group: self.group_id,
                x: e.x,
                y: e.y,
                z: e.z,
                tick: record.meta.last_tick,
            };
            let Some(bytes) = record.encode(&self.rules) else {
                continue;
            };
            let env = Envelope {
                to: Address::Group { id: to },
                from,
                via: self.group_id,
                // Unique per entity and sender: an entity leaves a group at most once a tick.
                seq: tick,
                trace: 0,
                hops: 0,
                kind: Kind::Handoff { entity: bytes },
                ack: Some(AckTo::Group(self.group_id)),
                resends: 0,
            };
            self.handing_off.track(&env, vec![Target::inbox(to)], tick);
            out.push((to, env));
        }
        out
    }

    pub fn heartbeat(&self) -> Heartbeat {
        Heartbeat {
            role: "group".into(),
            id: self.group_id,
            entities: self
                .entities
                .values()
                .map(|r| (r.entity.id, r.entity.x, r.entity.y, r.entity.z))
                .collect(),
            departures: self.departures.iter().copied().collect(),
            ..Heartbeat::default()
        }
    }

    pub fn take_bus_log(&mut self) -> Vec<BusMsg> {
        std::mem::take(&mut self.bus_log)
    }

    pub fn record_tick(&mut self, took: Duration) {
        let us = took.as_micros() as u64;
        self.counters.tick_us_sum += us;
        self.counters.tick_us_max = self.counters.tick_us_max.max(us);
        self.counters.ticks += 1;
    }

    /// This group's numbers over the last `secs` seconds (then they start again from zero).
    pub fn take_stats(&mut self, secs: f32) -> ProcessStats {
        let counters = self.take_counters();
        self.stats(counters, secs)
    }

    fn take_counters(&mut self) -> Counters {
        let (resent, lost) = self.sent.take_counts();
        let (h_resent, h_lost) = self.handing_off.take_counts();
        let (f_resent, f_lost) = self.forwarded_actions.take_counts();
        self.counters.resent += resent + h_resent + f_resent;
        self.counters.lost += lost + h_lost + f_lost;
        std::mem::take(&mut self.counters)
    }

    fn stats(&self, c: Counters, secs: f32) -> ProcessStats {
        let per_sec = |n: u64| n as f32 / secs;
        ProcessStats {
            role: "group".into(),
            id: self.group_id,
            players: self.entities.len() as u32,
            tick_ms_avg: (c.ticks > 0).then(|| c.tick_us_sum as f32 / c.ticks as f32 / 1000.0),
            tick_ms_max: (c.ticks > 0).then(|| c.tick_us_max as f32 / 1000.0),
            load_pct: (c.ticks > 0).then(|| stats::load_pct(c.tick_us_sum, c.ticks)),
            actions_local: per_sec(c.actions_local),
            actions_received: per_sec(c.actions_received),
            actions_sent: per_sec(c.actions_sent),
            actions_forwarded: per_sec(c.actions_forwarded),
            handoffs: per_sec(c.handoffs),
            resent: per_sec(c.resent),
            lost: per_sec(c.lost),
            saved: per_sec(c.saved),
            queries: per_sec(c.queries),
            ..ProcessStats::default()
        }
    }
}

// ---- Fake lag (debug) ----

/// Something a group received, held back while it has fake lag.
/// A hash of what saving an entity would write (position and components), never 0.
fn content_hash(e: &Entity) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    e.x.to_bits().hash(&mut h);
    e.y.to_bits().hash(&mut h);
    e.z.to_bits().hash(&mut h);
    let mut parts: Vec<(&str, Vec<u8>)> = e
        .components
        .iter()
        .map(|c| (c.type_name(), c.encode().unwrap_or_default()))
        .collect();
    parts.sort();
    parts.hash(&mut h);
    h.finish().max(1)
}

enum Inbound {
    Envelope(Envelope),
    Acks(Acks),
    Senses(SenseAnswers),
    Command(GroupCommand),
}

/// Fake network lag for one group: what arrives is handed over `lag` after it arrived, in
/// arrival order.
#[derive(Default)]
struct LagQueue {
    held: VecDeque<(Instant, Inbound)>,
}

impl LagQueue {
    fn push(&mut self, at: Instant, item: Inbound) {
        // Keep arrival order (messages from different subjects are gathered one subject at a time).
        let i = self
            .held
            .iter()
            .rposition(|(t, _)| *t <= at)
            .map_or(0, |i| i + 1);
        self.held.insert(i, (at, item));
    }

    /// Everything that's been held for at least `lag` by `now`, oldest first.
    fn take_due(&mut self, now: Instant, lag: Duration) -> Vec<Inbound> {
        let mut due = Vec::new();
        while self.held.front().is_some_and(|(at, _)| *at + lag <= now) {
            due.push(self.held.pop_front().expect("checked").1);
        }
        due
    }
}

// ---- The process ----

type LoadResult = (Vec<EntityId>, Result<Vec<SavedEntity>>);

struct DepartureFlush {
    players: Vec<EntityId>,
    task: tokio::task::JoinHandle<Result<()>>,
}

/// One group in a host process: its world, its subscriptions, and its fake lag.
struct Runner {
    world: GroupWorld,
    inbox: UnboundedReceiver<(Instant, Envelope)>,
    broadcast: UnboundedReceiver<(Instant, Envelope)>,
    acks: UnboundedReceiver<(Instant, Acks)>,
    senses: UnboundedReceiver<(Instant, SenseAnswers)>,
    spawn_receipts: UnboundedReceiver<SpawnReceipt>,
    spawns: VecDeque<SpawnRequest>,
    last_spawn_attempt: u64,
    /// One subject per entity it simulates (or just handed off); dropping a receiver unsubscribes.
    entity_subs: BTreeMap<EntityId, UnboundedReceiver<(Instant, Envelope)>>,
    /// Fake network lag (debug): everything this group receives and sends is held back this long.
    lag: Duration,
    received: LagQueue,
    /// Messages to send later: (when, subject, encoded). A task sends them in order.
    delayed: UnboundedSender<(Instant, String, Vec<u8>)>,
    /// When the last delayed message is due (later messages never overtake it).
    last_due: Instant,
    /// The world's store and the process's writer, if it saves.
    saving: Option<(Arc<dyn Store>, Saver)>,
    transactions: Option<tokio::task::JoinHandle<(Exchange, Result<Vec<Transaction>>)>>,
    departure_flush: Option<DepartureFlush>,
    /// Restores already in flight. Only one read per id can fence the store at a time.
    loading: BTreeSet<EntityId>,
    loaded: (UnboundedSender<LoadResult>, UnboundedReceiver<LoadResult>),
}

/// How a group process saves: to which store, through which writer, and how often each entity
/// is checked for changes.
#[derive(Clone)]
pub struct Saving {
    pub store: Arc<dyn Store>,
    pub saver: Saver,
    pub every: Duration,
}

impl Runner {
    async fn start(
        nats: &async_nats::Client,
        id: GroupId,
        rules: Arc<Rules>,
        assignment: Option<&Assignment>,
        saving: Option<&Saving>,
    ) -> Result<Self> {
        let mut world = GroupWorld::at_tick(id, rules, time::current_tick().saturating_sub(1));
        world.set_saving(saving.map(|s| time::ticks_in(s.every.as_millis() as u64)));
        if saving.is_some_and(|s| s.store.supports_transactions()) {
            world.enable_transactions();
        }
        let mut lag = Duration::ZERO;
        if let Some(a) = assignment {
            world.set_assignment(a);
            lag = lag_of(a, id);
        }
        let inbox = bus::subscribe_timed::<Envelope>(nats, &group_inbox_subject(id)).await?;
        let broadcast = bus::subscribe_timed::<Envelope>(nats, BROADCAST).await?;
        let acks = bus::subscribe_timed::<Acks>(nats, &group_acks_subject(id)).await?;
        let senses = bus::subscribe_timed::<SenseAnswers>(nats, &group_senses_subject(id)).await?;
        let spawn_receipts = bus::subscribe(nats, &spawn_receipt_subject(id)).await?;
        bus::publish(nats, HEARTBEATS.to_string(), &world.heartbeat()).await;
        // Sends held-back messages when they're due; ends when the runner is dropped.
        let (delayed, mut due) =
            tokio::sync::mpsc::unbounded_channel::<(Instant, String, Vec<u8>)>();
        let sender = nats.clone();
        tokio::spawn(async move {
            while let Some((at, subject, payload)) = due.recv().await {
                tokio::time::sleep_until(at.into()).await;
                bus::publish_bytes(&sender, subject, payload).await;
            }
        });
        info!(group = format!("{id:04x}"), "Server Entity Group started");
        Ok(Self {
            world,
            inbox,
            broadcast,
            acks,
            senses,
            spawn_receipts,
            spawns: VecDeque::new(),
            last_spawn_attempt: 0,
            entity_subs: BTreeMap::new(),
            lag,
            received: LagQueue::default(),
            delayed,
            last_due: Instant::now(),
            saving: saving.map(|s| (s.store.clone(), s.saver.clone())),
            loading: BTreeSet::new(),
            loaded: tokio::sync::mpsc::unbounded_channel(),
            transactions: None,
            departure_flush: None,
        })
    }

    fn drained(&self) -> bool {
        self.world.entity_count() == 0
            && self.world.unconfirmed() == 0
            && self.world.moved.is_empty()
            && self.spawns.is_empty()
            && self.loading.is_empty()
            && self.world.departures.is_empty()
            && !self.lagging()
    }

    fn lagging(&self) -> bool {
        !self.lag.is_zero() || !self.received.held.is_empty() || Instant::now() < self.last_due
    }

    /// A command from the orchestrator (spawn, release, leave), held back like everything else.
    fn command(&mut self, at: Instant, cmd: GroupCommand) {
        if self.lagging() {
            self.received.push(at, Inbound::Command(cmd));
        } else {
            self.world.command(cmd);
        }
    }

    /// Restore saved entities read since the last tick, and start reading the ones the
    /// orchestrator just asked for.
    fn load(&mut self, tick: u64) {
        while let Ok((ids, result)) = self.loaded.1.try_recv() {
            for id in ids {
                self.loading.remove(&id);
            }
            match result {
                Ok(saved) => {
                    let n = self.world.restore(saved, tick.saturating_sub(1));
                    if n > 0 {
                        info!(
                            group = format!("{:04x}", self.world.group_id),
                            n, "saved entities brought back"
                        );
                    }
                }
                Err(err) => warn!(%err, "reading saved entities failed"),
            }
        }
        let mut ids = self.world.take_loads();
        ids.retain(|id| !self.loading.contains(id));
        if ids.is_empty() {
            return;
        }
        let Some((store, _)) = &self.saving else {
            warn!(
                n = ids.len(),
                "asked to bring back saved entities, but this process has no store (--store)"
            );
            return;
        };
        self.loading.extend(ids.iter().copied());
        let (store, tx) = (store.clone(), self.loaded.0.clone());
        tokio::spawn(async move {
            let result = store.recover(ids.clone(), time::current_tick()).await;
            let _ = tx.send((ids, result));
        });
    }

    async fn receive_transaction_updates(&mut self, tick: u64) -> Result<()> {
        if self
            .transactions
            .as_ref()
            .is_some_and(|task| task.is_finished())
        {
            let (request, response) = self.transactions.take().expect("finished task").await?;
            match response {
                Ok(entries) => self.world.receive_transactions(entries, tick),
                Err(err) => {
                    debug!(%err, "transaction store round failed, retrying");
                    self.world.retry_transaction_exchange(request);
                }
            }
        }
        Ok(())
    }

    fn poll_transactions(&mut self, tick: u64) {
        if self.transactions.is_some() {
            return;
        }
        if let Some((store, _)) = &self.saving {
            if let Some(request) = self.world.transaction_exchange(tick) {
                let store = store.clone();
                self.transactions = Some(tokio::spawn(async move {
                    let response = store.exchange(request.clone()).await;
                    (request, response)
                }));
            }
        }
    }

    async fn poll_departures(&mut self) -> Result<()> {
        let Some((_, saver)) = &self.saving else {
            return Ok(());
        };
        if self
            .departure_flush
            .as_ref()
            .is_some_and(|flush| flush.task.is_finished())
        {
            let flush = self
                .departure_flush
                .take()
                .expect("finished departure write");
            flush.task.await??;
            for id in flush.players {
                self.world.departures.remove(&id);
            }
        }
        if self.departure_flush.is_none() && !self.world.departures.is_empty() {
            let players = self.world.departures.iter().copied().collect();
            let saver = saver.clone();
            let task = tokio::spawn(async move { saver.flush().await });
            self.departure_flush = Some(DepartureFlush { players, task });
        }
        Ok(())
    }

    /// Send now, or after the fake lag.
    async fn send(&mut self, nats: &async_nats::Client, subject: String, payload: Vec<u8>) {
        let now = Instant::now();
        if self.lag.is_zero() && now >= self.last_due {
            bus::publish_bytes(nats, subject, payload).await;
            return;
        }
        let at = (now + self.lag).max(self.last_due);
        self.last_due = at;
        let _ = self.delayed.send((at, subject, payload));
    }

    /// One tick of this group: take in what arrived, simulate, publish. Debug traffic goes into
    /// `bus_log` and `streams`, sent once for the whole process.
    async fn tick(
        &mut self,
        nats: &async_nats::Client,
        tick: u64,
        bus_log: &mut Vec<BusMsg>,
        streams: &mut Vec<StreamMsg>,
    ) -> Result<()> {
        let started = Instant::now();
        let id = self.world.group_id;
        let mut arrived: Vec<(Instant, Inbound)> = Vec::new();
        while let Ok((at, env)) = self.inbox.try_recv() {
            arrived.push((at, Inbound::Envelope(env)));
        }
        while let Ok((at, env)) = self.broadcast.try_recv() {
            arrived.push((at, Inbound::Envelope(env)));
        }
        for rx in self.entity_subs.values_mut() {
            while let Ok((at, env)) = rx.try_recv() {
                arrived.push((at, Inbound::Envelope(env)));
            }
        }
        while let Ok((at, acks)) = self.acks.try_recv() {
            arrived.push((at, Inbound::Acks(acks)));
        }
        while let Ok((at, answers)) = self.senses.try_recv() {
            arrived.push((at, Inbound::Senses(answers)));
        }
        let ready: Vec<Inbound> = if self.lagging() {
            for (at, item) in arrived {
                self.received.push(at, item);
            }
            self.received.take_due(started, self.lag)
        } else {
            arrived.into_iter().map(|(_, item)| item).collect()
        };
        for item in ready {
            match item {
                Inbound::Envelope(env) => self.world.receive(env),
                Inbound::Acks(acks) => self.world.receive_acks(acks),
                Inbound::Senses(answers) => self.world.receive_senses(answers),
                Inbound::Command(cmd) => self.world.command(cmd),
            }
        }
        self.load(tick);
        self.receive_transaction_updates(tick).await?;

        self.world.step(tick);
        self.poll_transactions(tick);
        if let Some((_, saver)) = &self.saving {
            saver.queue(self.world.take_saves());
        }
        self.poll_departures().await?;

        // Reports first: an entity handed off this tick is still in this tick's report, and its
        // new group reports it from the next tick, so it never vanishes in between.
        let mut out: Vec<(String, Option<Vec<u8>>)> = Vec::new();
        for (spatial, report) in self.world.take_reports(tick) {
            streams.push(StreamMsg {
                from: id,
                to: spatial,
                kind: StreamKind::Report,
                n: report.entities.len() as u32,
            });
            out.push((spatial_reports_subject(spatial), bus::encode_now(&report)));
        }
        for (to, env) in self.world.take_releases(tick) {
            out.push((group_inbox_subject(to), bus::encode_now(&env)));
        }
        for (subject, env) in self.world.take_outbox() {
            out.push((subject, bus::encode_now(&env)));
        }
        for (subject, acks) in self.world.take_acks() {
            out.push((subject, bus::encode_now(&acks)));
        }
        while let Ok(receipt) = self.spawn_receipts.try_recv() {
            if self
                .spawns
                .front()
                .is_some_and(|request| request.tick == receipt.tick)
            {
                self.spawns.pop_front();
                self.last_spawn_attempt = 0;
            }
        }
        let entities = self.world.take_spawns();
        if !entities.is_empty() {
            self.spawns.push_back(SpawnRequest {
                from_group: id,
                entities,
                tick,
            });
        }
        if let Some(request) = self.spawns.front() {
            if tick.saturating_sub(self.last_spawn_attempt) >= time::ticks_in(400) {
                out.push((SPAWNS.to_string(), bus::encode_now(request)));
                self.last_spawn_attempt = tick;
            }
        }
        for (subject, payload) in out {
            if let Some(payload) = payload {
                self.send(nats, subject, payload).await;
            }
        }
        bus_log.extend(self.world.take_bus_log());

        // Listen to exactly the entity subjects this group is responsible for now.
        let wanted = self.world.listening_entities();
        self.entity_subs.retain(|e, _| wanted.contains(e));
        for e in wanted {
            if let std::collections::btree_map::Entry::Vacant(slot) = self.entity_subs.entry(e) {
                slot.insert(bus::subscribe_timed(nats, &entity_subject(e)).await?);
            }
        }
        // Heartbeats aren't held back: they're how the orchestrator knows the group is alive,
        // and a slow link isn't a dead process.
        if tick.is_multiple_of(time::ticks_in(500)) {
            bus::publish(nats, HEARTBEATS.to_string(), &self.world.heartbeat()).await;
        }
        self.world.record_tick(started.elapsed());
        Ok(())
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.take_group_work();
        if let Some(task) = &self.transactions {
            task.abort();
        }
        if let Some(flush) = &self.departure_flush {
            flush.task.abort();
        }
    }
}

impl Runner {
    fn take_group_work(&mut self) -> Counters {
        let work = self.world.take_counters();
        stats::record_group_work(
            work.actions_local + work.actions_received,
            work.handoffs,
            work.resent,
            work.lost,
        );
        work
    }
}

/// This group's fake lag in the assignment.
fn lag_of(a: &Assignment, group: GroupId) -> Duration {
    let ms = a
        .group_lag
        .iter()
        .find(|(g, _)| *g == group)
        .map_or(0, |(_, ms)| *ms);
    Duration::from_millis(u64::from(ms))
}

/// A group host process: runs its first group, then whatever groups the orchestrator starts here.
pub async fn run(
    nats: async_nats::Client,
    rules: Arc<Rules>,
    first_group: Option<GroupId>,
    saving: Option<Saving>,
) -> Result<()> {
    bus::with_protocol(
        &nats,
        bus::ProtocolRole::Group,
        run_host(nats.clone(), rules, first_group, saving),
    )
    .await
}

async fn run_host(
    nats: async_nats::Client,
    rules: Arc<Rules>,
    first_group: Option<GroupId>,
    saving: Option<Saving>,
) -> Result<()> {
    let mut shutdown = Shutdown::listen()?;
    stats::READINESS.waiting("waiting for a world assignment");
    let host_id = random_process_id(false);
    let first = first_group
        .filter(|&id| id != 0 && !worldmesh_core::subjects::is_spatial_id(id))
        .unwrap_or_else(|| random_process_id(false));
    let mut assignment: Option<Assignment> = None;
    let mut runners: BTreeMap<GroupId, Runner> = BTreeMap::new();
    runners.insert(
        first,
        Runner::start(&nats, first, rules.clone(), None, saving.as_ref()).await?,
    );

    let mut assignments = bus::subscribe::<Assignment>(&nats, ASSIGNMENTS).await?;
    let mut commands = bus::subscribe_timed::<GroupCommand>(&nats, GROUP_COMMANDS).await?;
    let mut leaves = bus::subscribe_timed::<PlayerLeave>(&nats, PLAYER_LEAVES).await?;
    let mut hosts = bus::subscribe::<HostCommand>(&nats, HOST_COMMANDS).await?;
    stats::spawn_reporter(nats.clone(), "group-host", host_id);
    info!(
        process = format!("{host_id:04x}"),
        tick_ms = time::tick_ms(),
        "group process running"
    );
    let heartbeat = |runners: &BTreeMap<GroupId, Runner>, draining, departed| Heartbeat {
        role: "host".into(),
        id: host_id,
        groups: runners.keys().copied().collect(),
        draining,
        departed,
        ..Heartbeat::default()
    };
    bus::publish(
        &nats,
        HEARTBEATS.to_string(),
        &heartbeat(&runners, false, false),
    )
    .await;
    let mut last_stats = Instant::now();
    let mut draining = false;
    let mut stopping = BTreeSet::new();

    loop {
        tokio::select! {
            signal = shutdown.wait(), if !draining => {
                signal?;
                draining = true;
                stats::READINESS.drain();
                info!(process = format!("{host_id:04x}"), "draining group host");
                bus::publish(&nats, HEARTBEATS.to_string(), &heartbeat(&runners, true, false)).await;
            }
            _ = tokio::time::sleep(time::until_next_tick()) => {}
        }
        let tick = time::current_tick();
        let started = Instant::now();

        while let Ok(a) = assignments.try_recv() {
            if assignment.as_ref().is_some_and(|last| a.term < last.term) {
                continue;
            }
            bus::set_binary(a.binary_bus);
            bus::set_fake_loss(a.fake_loss);
            runners.retain(|id, _| !a.retired_groups.contains(id));
            for (id, r) in runners.iter_mut() {
                r.world.set_assignment(&a);
                let lag = lag_of(&a, *id);
                if lag != r.lag {
                    info!(
                        group = format!("{id:04x}"),
                        ms = lag.as_millis() as u64,
                        "fake lag"
                    );
                    r.lag = lag;
                }
            }
            assignment = Some(a);
            stats::READINESS.refresh();
        }
        while let Ok(cmd) = hosts.try_recv() {
            if cmd.host != host_id || assignment.as_ref().is_some_and(|a| cmd.term < a.term) {
                continue;
            }
            for id in cmd.start {
                if draining
                    || assignment
                        .as_ref()
                        .is_some_and(|a| a.retired_groups.contains(&id))
                {
                    continue;
                }
                if let std::collections::btree_map::Entry::Vacant(slot) = runners.entry(id) {
                    slot.insert(
                        Runner::start(
                            &nats,
                            id,
                            rules.clone(),
                            assignment.as_ref(),
                            saving.as_ref(),
                        )
                        .await?,
                    );
                }
            }
            stopping.extend(cmd.stop);
            bus::publish(
                &nats,
                HEARTBEATS.to_string(),
                &heartbeat(&runners, draining, false),
            )
            .await;
        }
        while let Ok((at, cmd)) = commands.try_recv() {
            for r in runners.values_mut() {
                r.command(at, cmd.clone());
            }
        }
        while let Ok((at, leave)) = leaves.try_recv() {
            for r in runners.values_mut() {
                r.command(at, leave.into());
            }
        }

        let (mut bus_log, mut streams) = (Vec::new(), Vec::new());
        for r in runners.values_mut() {
            r.tick(&nats, tick, &mut bus_log, &mut streams).await?;
        }
        runners.retain(|id, runner| !stopping.contains(id) || !runner.drained());
        stopping.retain(|id| runners.contains_key(id));
        if draining
            && assignment.as_ref().is_some_and(|a| {
                runners
                    .keys()
                    .all(|id| a.draining_groups.contains(id) || !a.groups.contains(id))
            })
            && runners.values().all(Runner::drained)
        {
            if let Some(saving) = &saving {
                saving.saver.flush().await?;
            }
            bus::publish(
                &nats,
                HEARTBEATS.to_string(),
                &heartbeat(&runners, true, true),
            )
            .await;
            nats.flush().await?;
            info!(process = format!("{host_id:04x}"), "group host drained");
            return Ok(());
        }
        let report = DebugReport {
            from: host_id,
            tick,
            bus: bus_log,
            streams,
        };
        bus::publish(&nats, DEBUG_REPORTS.to_string(), &report).await;

        if tick.is_multiple_of(time::ticks_in(500)) {
            bus::publish(
                &nats,
                HEARTBEATS.to_string(),
                &heartbeat(&runners, draining, false),
            )
            .await;
        }
        // Each group's own numbers, once a second (the process's CPU and memory come from the
        // reporter spawned above).
        let secs = last_stats.elapsed().as_secs_f32();
        if secs >= 1.0 {
            last_stats = Instant::now();
            for r in runners.values_mut() {
                let work = r.take_group_work();
                bus::publish(&nats, STATS.to_string(), &r.world.stats(work, secs)).await;
            }
        }
        stats::PLAYERS.store(
            runners
                .values()
                .map(|r| r.world.entity_count() as u64)
                .sum(),
            Relaxed,
        );
        stats::record_tick(started.elapsed());
    }
}

#[cfg(test)]
pub(crate) mod tests;
