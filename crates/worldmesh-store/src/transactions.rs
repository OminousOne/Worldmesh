//! The durable decision and votes for a game transaction.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{EntityId, SavedEntity};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Proposal {
    pub id: String,
    pub name: String,
    /// The first participant proposed the transaction.
    pub participants: Vec<EntityId>,
    pub body: Vec<u8>,
    pub expires: u64,
}

#[derive(Clone, Debug)]
pub struct Vote {
    pub proposal: String,
    pub participant: EntityId,
    /// The proposed snapshot, or None to reject.
    pub change: Option<SavedEntity>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decision {
    Pending,
    Committed(u64),
    Aborted,
}

/// One group's batch of journal writes and reads. Retrying a batch is safe.
#[derive(Clone, Default)]
pub struct Exchange {
    pub tick: u64,
    pub owned: Vec<EntityId>,
    pub watching: Vec<String>,
    pub proposals: Vec<Proposal>,
    pub votes: Vec<Vote>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Transaction {
    pub proposal: Proposal,
    pub decision: Decision,
    votes: BTreeMap<EntityId, SavedEntity>,
}

impl Transaction {
    pub(crate) fn new(proposal: Proposal) -> Self {
        Self {
            proposal,
            decision: Decision::Pending,
            votes: BTreeMap::new(),
        }
    }

    pub fn prepared(&self, id: EntityId) -> bool {
        self.votes.contains_key(&id)
    }

    /// Advance the journal. The caller must persist a commit and its snapshots together.
    pub(crate) fn advance(&mut self, tick: u64, votes: &[Vote]) -> Vec<SavedEntity> {
        if self.decision != Decision::Pending {
            return Vec::new();
        }
        if tick >= self.proposal.expires {
            self.abort();
            return Vec::new();
        }
        for vote in votes.iter().filter(|v| v.proposal == self.proposal.id) {
            if !self.proposal.participants.contains(&vote.participant) {
                continue;
            }
            let Some(change) = vote.change.as_ref().filter(|s| s.id == vote.participant) else {
                self.abort();
                return Vec::new();
            };
            self.votes
                .entry(vote.participant)
                .or_insert_with(|| change.clone());
        }
        if self.votes.len() != self.proposal.participants.len() {
            return Vec::new();
        }
        // Fence off a save the old owner queued on the tick it handed the entity off.
        let tick = self
            .votes
            .values()
            .map(|s| s.tick)
            .fold(tick, u64::max)
            .saturating_add(1);
        self.decision = Decision::Committed(tick);
        std::mem::take(&mut self.votes)
            .into_values()
            .map(|mut saved| {
                saved.tick = tick;
                saved
            })
            .collect()
    }

    pub(crate) fn abort(&mut self) {
        self.decision = Decision::Aborted;
        self.votes.clear();
    }
}
