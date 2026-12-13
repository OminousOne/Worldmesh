use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use worldmesh_core::protocol::{Assignment, EntityId, GroupId, NewEntity};

/// The control decisions a successor must preserve. Live locations are learned from heartbeats.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Checkpoint {
    pub term: u64,
    pub assignment: Option<Assignment>,
    pub groups: u32,
    pub spatial: u32,
    pub next_spawn: EntityId,
    pub next_player: EntityId,
    pub placed: BTreeMap<EntityId, (GroupId, NewEntity)>,
    /// Each group sends one batch at a time in tick order.
    pub accepted: BTreeMap<GroupId, u64>,
    pub players: BTreeMap<EntityId, (u32, u64)>,
    pub retired: BTreeSet<GroupId>,
    pub to_recover: Vec<EntityId>,
    pub loading: BTreeMap<EntityId, GroupId>,
    pub sessions: super::sessions::Directory,
}
