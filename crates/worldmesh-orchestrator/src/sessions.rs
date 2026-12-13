use std::collections::BTreeMap;
use std::time::Instant;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use worldmesh_core::protocol::{
    Character, EntityId, JoinRequest, PlayerIdRequest, SessionChange, SessionOwner, SessionReply,
    SessionRequest, SessionResult, SessionStart,
};
use worldmesh_core::subjects::session_replies_subject;
use worldmesh_core::{bus, time};

use crate::recovery::{Lost, PlayerJoin};
use crate::Orchestrator;

const CLAIM_MS: u64 = 15_000;
// Allow the owning group to send its next 500 ms heartbeat after the gateway releases.
const DEPARTURE_REPORT_MS: u64 = 750;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Directory {
    accounts: BTreeMap<String, Entry>,
    by_id: BTreeMap<EntityId, String>,
    closed: BTreeMap<String, SessionOwner>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    id: EntityId,
    started_ms: u64,
    owner: SessionOwner,
    generation: u32,
    /// None while the character lookup is pending.
    start: Option<SessionStart>,
    join: Option<JoinRequest>,
    x: f32,
    y: f32,
    #[serde(default)]
    z: f32,
    attached: bool,
    until_ms: Option<u64>,
    release: Option<Release>,
    #[serde(default)]
    released: bool,
    #[serde(default)]
    released_ms: u64,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Release {
    Transfer(SessionOwner),
    Expire,
}

impl Directory {
    pub fn holds(&self, id: EntityId) -> bool {
        self.by_id.contains_key(&id)
    }

    pub fn gateways(&self) -> impl Iterator<Item = u32> + '_ {
        self.accounts.values().map(|e| e.owner.gateway)
    }

    pub fn character(&self, id: EntityId) -> Option<Character> {
        let account = self.by_id.get(&id)?;
        let entry = self.accounts.get(account)?;
        Some(Character {
            account: account.clone(),
            started_ms: entry.started_ms,
        })
    }

    /// Cache the fresh spawn as opaque bytes for recovery without running join again.
    pub fn note_join(&mut self, join: &JoinRequest) -> bool {
        let Some(account) = self.by_id.get(&join.id) else {
            return join.owner.is_none();
        };
        let entry = self.accounts.get_mut(account).expect("session id");
        if join.owner != Some(entry.owner)
            || join.gateway != entry.owner.gateway
            || matches!(entry.release, Some(Release::Expire))
            || entry.start == Some(SessionStart::Saved)
        {
            return false;
        }
        if entry.join.is_none() {
            entry.x = join.x;
            entry.y = join.y;
            entry.z = join.z;
            entry.join = Some(join.clone());
        }
        true
    }

    fn remove(&mut self, account: &str) -> Option<Entry> {
        let entry = self.accounts.remove(account)?;
        self.by_id.remove(&entry.id);
        self.closed.insert(account.to_owned(), entry.owner);
        Some(entry)
    }

    pub fn abandon(&mut self, gateway: u32) -> Vec<EntityId> {
        let accounts: Vec<_> = self
            .accounts
            .iter()
            .filter(|(_, e)| e.owner.gateway == gateway)
            .map(|(account, _)| account.clone())
            .collect();
        accounts
            .iter()
            .filter_map(|name| self.remove(name).map(|e| e.id))
            .collect()
    }
}

impl Orchestrator {
    async fn session_reply(&self, account: String, owner: SessionOwner, result: SessionResult) {
        bus::publish(
            &self.nats,
            session_replies_subject(owner.gateway),
            &SessionReply {
                account,
                owner,
                result,
            },
        )
        .await;
    }

    pub(crate) async fn session_request(&mut self, request: SessionRequest) -> Result<()> {
        let SessionRequest {
            account,
            owner,
            change,
        } = request;
        if account.is_empty() || owner.gateway == 0 {
            return Ok(());
        }
        self.gateways.insert(owner.gateway, Instant::now());
        if matches!(change, SessionChange::Claim) {
            return self.claim_session(account, owner).await;
        }
        let Some(entry) = self
            .sessions
            .accounts
            .get_mut(&account)
            .filter(|e| e.owner == owner)
        else {
            return Ok(());
        };
        match change {
            SessionChange::Attached => {
                if !entry.attached && entry.release.is_none() {
                    entry.attached = true;
                    entry.until_ms = None;
                    self.checkpoint_dirty = true;
                }
            }
            SessionChange::Away { until_ms, x, y, z } => {
                if entry.release.is_none() && (!entry.attached || entry.until_ms != Some(until_ms))
                {
                    entry.attached = true;
                    entry.until_ms = Some(until_ms);
                    (entry.x, entry.y, entry.z) = (x, y, z);
                    self.checkpoint_dirty = true;
                }
            }
            SessionChange::Released { x, y, z } => {
                if let Some(release) = entry.release {
                    let id = entry.id;
                    match release {
                        Release::Expire => {
                            if !entry.released {
                                entry.released = true;
                                entry.released_ms = time::world_ms();
                                self.player_left(id);
                                self.checkpoint().await?;
                            }
                            return Ok(());
                        }
                        Release::Transfer(next) => {
                            entry.release = None;
                            entry.owner = next;
                            entry.generation += 1;
                            entry.attached = false;
                            entry.until_ms = Some(time::world_ms() + CLAIM_MS);
                            (entry.x, entry.y, entry.z) = (x, y, z);
                            let rebind = |join: &mut JoinRequest| {
                                join.gateway = next.gateway;
                                join.owner = Some(next);
                            };
                            if let Some(join) = &mut entry.join {
                                rebind(join);
                            }
                            if let Some(join) = self.pending_joins.get_mut(&id) {
                                rebind(join);
                            }
                            if let Some(player) = self.players.get_mut(&id) {
                                player.gateway = next.gateway;
                                player.last_join = Instant::now();
                                if let Some(lost) = self.recovery.lost.get_mut(&id) {
                                    *lost = Lost::Player(*player);
                                }
                            }
                        }
                    }
                    self.checkpoint().await?;
                }
            }
            SessionChange::Missing => {
                let id = entry.id;
                if entry.release.is_some()
                    || self.members.contains_key(&id)
                    || self.unconfirmed_placements.contains_key(&id)
                    || self.pending_loads.contains_key(&id)
                    || self.moves_sent.contains_key(&id)
                {
                    return Ok(());
                }
                if let Some(join) = &entry.join {
                    self.pending_joins.entry(id).or_insert_with(|| join.clone());
                } else if entry.start == Some(SessionStart::Saved) {
                    if let Some(store) = &self.store {
                        let found = store.locate(vec![id]).await?;
                        self.place_saved(
                            found.into_iter().map(|c| (c.id, c.x, c.y, c.z)).collect(),
                        )
                        .await?;
                    }
                }
            }
            SessionChange::Claim => unreachable!("handled above"),
        }
        Ok(())
    }

    async fn claim_session(&mut self, account: String, owner: SessionOwner) -> Result<()> {
        let now = time::world_ms();
        if now.saturating_sub(owner.since_ms) > CLAIM_MS
            || self
                .sessions
                .closed
                .get(&account)
                .is_some_and(|&ended| owner <= ended)
        {
            self.session_reply(account, owner, SessionResult::Superseded)
                .await;
            return Ok(());
        }
        if let Some(entry) = self.sessions.accounts.get_mut(&account) {
            if owner < entry.owner
                || matches!(entry.release, Some(Release::Transfer(next)) if owner < next)
            {
                self.session_reply(account, owner, SessionResult::Superseded)
                    .await;
                return Ok(());
            }
            if entry.release.is_none() && entry.until_ms.is_some_and(|until| until <= now) {
                entry.release = Some(Release::Expire);
                self.checkpoint().await?;
                return Ok(());
            }
            if owner != entry.owner {
                if entry.release.is_none()
                    || matches!(entry.release, Some(Release::Transfer(next)) if owner > next)
                {
                    entry.release = Some(Release::Transfer(owner));
                    self.checkpoint().await?;
                }
                return Ok(());
            }
            if entry.release.is_some() {
                return Ok(());
            }
        } else {
            let request = PlayerIdRequest {
                gateway: owner.gateway,
                count: 1,
                above: 0,
            };
            let id = self
                .player_ids
                .request(&request, true)
                .expect("one id")
                .first;
            self.sessions.by_id.insert(id, account.clone());
            self.sessions.accounts.insert(
                account.clone(),
                Entry {
                    id,
                    started_ms: now,
                    owner,
                    generation: 1,
                    start: None,
                    join: None,
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    attached: false,
                    until_ms: Some(now + CLAIM_MS),
                    release: None,
                    released: false,
                    released_ms: 0,
                },
            );
            // Reserve the id before a retryable write rekeys a saved character.
            self.checkpoint().await?;
        }

        let entry = self
            .sessions
            .accounts
            .get(&account)
            .expect("claim recorded");
        let id = entry.id;
        if entry.start.is_none() {
            if self.groups_accepting_entities().is_empty() {
                return Ok(());
            }
            let restored = match &self.store {
                Some(store) => {
                    store
                        .claim_character(
                            worldmesh_store::Character {
                                account: account.clone(),
                                started_ms: entry.started_ms,
                            },
                            id,
                            time::current_tick(),
                        )
                        .await?
                }
                None => None,
            };
            let entry = self
                .sessions
                .accounts
                .get_mut(&account)
                .expect("claim recorded");
            if let Some(c) = restored {
                entry.start = Some(SessionStart::Saved);
                (entry.x, entry.y, entry.z) = (c.x, c.y, c.z);
                self.players.insert(
                    id,
                    PlayerJoin {
                        gateway: owner.gateway,
                        first_tick: c.tick,
                        last_join: Instant::now(),
                    },
                );
                self.place_saved(vec![(id, c.x, c.y, c.z)]).await?;
            } else {
                entry.start = Some(SessionStart::Fresh);
            }
            self.checkpoint().await?;
        }

        let entry = self
            .sessions
            .accounts
            .get(&account)
            .expect("claim recorded");
        let (x, y, z) = self
            .members
            .get(&id)
            .map_or((entry.x, entry.y, entry.z), |&(_, x, y, z)| (x, y, z));
        let start = match entry.start.expect("placement selected") {
            SessionStart::Fresh if entry.join.is_some() => SessionStart::Live,
            start => start,
        };
        let generation = entry.generation;
        self.session_reply(
            account,
            owner,
            SessionResult::Granted {
                id,
                start,
                generation,
                x,
                y,
                z,
            },
        )
        .await;
        Ok(())
    }

    pub(crate) async fn service_sessions(&mut self) -> Result<()> {
        let now = time::world_ms();
        let mut dirty = false;
        let gone: Vec<_> = self
            .sessions
            .accounts
            .iter()
            .filter(|(_, entry)| {
                entry.released
                    && now.saturating_sub(entry.released_ms) >= DEPARTURE_REPORT_MS
                    && !self.members.contains_key(&entry.id)
                    && !self.moves_sent.contains_key(&entry.id)
                    && !self
                        .groups
                        .values()
                        .any(|group| group.departures.contains(&entry.id))
            })
            .map(|(account, _)| account.clone())
            .collect();
        for account in gone {
            self.sessions.remove(&account);
            dirty = true;
        }
        self.sessions
            .closed
            .retain(|_, owner| now.saturating_sub(owner.since_ms) <= CLAIM_MS);
        let mut requests = Vec::new();
        for (account, entry) in &mut self.sessions.accounts {
            if entry.release.is_none() && entry.until_ms.is_some_and(|until| now >= until) {
                entry.release = Some(Release::Expire);
                dirty = true;
            }
            if let Some(release) = entry.release {
                requests.push((
                    account.clone(),
                    entry.owner,
                    SessionResult::Release {
                        id: entry.id,
                        expire: matches!(release, Release::Expire),
                    },
                ));
            }
        }
        if dirty {
            self.checkpoint().await?;
        }
        for (account, owner, result) in requests {
            self.session_reply(account, owner, result).await;
        }
        Ok(())
    }
}
