use std::collections::BTreeMap;
use std::time::Instant;

use anyhow::Result;
use worldmesh_core::protocol::{EntityId, JoinRequest};
use worldmesh_store::{Checkpoint, EntityLocation};

/// The gateway and first join tick that identify an active player's entity.
#[derive(Clone, Copy)]
pub(crate) struct PlayerJoin {
    pub gateway: u32,
    pub first_tick: u64,
    pub last_join: Instant,
}

#[derive(Clone, Copy)]
pub(crate) enum Lost {
    Spawned,
    Player(PlayerJoin),
}

impl Lost {
    fn claimed(self, join: Option<&JoinRequest>) -> bool {
        match self {
            Self::Spawned => true,
            Self::Player(player) => join.is_some_and(|join| join.gateway == player.gateway),
        }
    }

    fn matches(self, checkpoint: &Checkpoint) -> bool {
        match self {
            Self::Spawned => true,
            Self::Player(player) => checkpoint.tick >= player.first_tick,
        }
    }
}

pub(crate) type Lookup = (Instant, Vec<EntityId>, Result<Vec<Checkpoint>>);

#[derive(Default)]
pub(crate) struct Recovery {
    pub lost: BTreeMap<EntityId, Lost>,
    /// Surviving groups must report after this instant before we decide an entity is missing.
    pub after: Option<Instant>,
    pub reading: bool,
    pub retry_at: Option<Instant>,
}

impl Recovery {
    pub fn candidates(&self, joins: &BTreeMap<EntityId, JoinRequest>) -> Vec<EntityId> {
        self.lost
            .iter()
            .filter_map(|(&id, &entity)| entity.claimed(joins.get(&id)).then_some(id))
            .collect()
    }

    pub fn found(
        &mut self,
        requested: Vec<EntityId>,
        checkpoints: Vec<Checkpoint>,
        joins: &BTreeMap<EntityId, JoinRequest>,
    ) -> Vec<EntityLocation> {
        let checkpoints: BTreeMap<_, _> = checkpoints.into_iter().map(|c| (c.id, c)).collect();
        let mut found = Vec::new();
        for id in requested {
            let Some(&entity) = self.lost.get(&id) else {
                continue;
            };
            let claimed = entity.claimed(joins.get(&id));
            self.lost.remove(&id);
            if let Some(c) = checkpoints
                .get(&id)
                .filter(|c| claimed && entity.matches(c))
            {
                found.push((id, c.x, c.y, c.z));
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn join(id: EntityId, gateway: u32) -> JoinRequest {
        JoinRequest {
            owner: None,
            id,
            gateway,
            x: 0.0,
            y: 0.0,
            z: 0.0,
            kind: 0,
            parts: vec![],
        }
    }

    #[test]
    fn only_the_holding_gateway_can_claim_a_checkpoint_from_this_players_session() {
        let player = PlayerJoin {
            gateway: 1,
            first_tick: 20,
            last_join: Instant::now(),
        };
        let spawned = worldmesh_core::protocol::SPAWNED_ID_START;
        let mut recovery = Recovery::default();
        recovery.lost.extend([
            (4, Lost::Player(player)),
            (5, Lost::Player(player)),
            (6, Lost::Player(player)),
            (spawned, Lost::Spawned),
        ]);
        let joins = BTreeMap::from([(4, join(4, 1)), (5, join(5, 1)), (6, join(6, 2))]);
        let ids = recovery.candidates(&joins);
        assert_eq!(ids, [4, 5, spawned]);
        let point = |id, tick| Checkpoint {
            id,
            x: 1.0,
            y: 2.0,
            z: 0.0,
            tick,
        };
        let found = recovery.found(
            ids,
            vec![point(4, 22), point(5, 19), point(spawned, 8)],
            &joins,
        );
        assert_eq!(found, [(4, 1.0, 2.0, 0.0), (spawned, 1.0, 2.0, 0.0)]);
        assert!(
            !recovery.lost.contains_key(&5),
            "a fresh join can now go ahead"
        );
        assert!(
            recovery.lost.contains_key(&6),
            "the holding gateway has not claimed it"
        );
    }
}
