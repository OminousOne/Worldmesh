//! Game transactions prepare component changes in the groups that own the participants.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use worldmesh_core::protocol::{EntityId, Envelope};
use worldmesh_core::{codec, subjects::random_gateway_id, time};
use worldmesh_store::transactions::{Exchange, Proposal, Vote};

use crate::{Component, Entity, Message, Rules};

/// Who is taking part in an exchange.
pub struct TransactionContext<'a> {
    /// The entity that proposed it.
    pub proposer: EntityId,
    /// Every participant, with the proposer first.
    pub participants: &'a [EntityId],
}

/// A participant's working copy. Edits to its components become visible only on commit.
pub struct Participant<'a>(pub(crate) &'a mut Entity);

impl std::ops::Deref for Participant<'_> {
    type Target = Entity;

    fn deref(&self) -> &Entity {
        self.0
    }
}

impl Participant<'_> {
    /// Edit a component on this participant.
    pub fn get_mut<T: Component>(&mut self) -> Option<&mut T> {
        self.0.get_mut::<T>()
    }
}

/// Why a proposal could not be queued by [`crate::Me::transaction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionError {
    /// The world has no shared store or the proposing kind is not marked saved.
    Unavailable,
    /// The same message type needs a handler registered with [`crate::World::transaction`].
    Unregistered,
    /// Supply one to fifteen distinct other entities.
    InvalidParticipants,
    /// The proposal could not be serialized.
    Encoding,
}

impl std::fmt::Display for TransactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => {
                f.write_str("transactions require a shared store and a saved kind")
            }
            Self::Unregistered => f.write_str("no transaction handler for this message"),
            Self::InvalidParticipants => {
                f.write_str("expected one to fifteen distinct other entities")
            }
            Self::Encoding => f.write_str("could not encode transaction proposal"),
        }
    }
}

impl std::error::Error for TransactionError {}

pub(crate) type Handler =
    Arc<dyn Fn(&mut Participant<'_>, &[u8], &TransactionContext<'_>) -> bool + Send + Sync>;

pub(crate) fn proposal<M: Message>(
    rules: &Rules,
    from: EntityId,
    tick: u64,
    sequence: u64,
    others: &[EntityId],
    message: M,
) -> Result<Proposal, TransactionError> {
    if !rules.has_transaction::<M>() {
        return Err(TransactionError::Unregistered);
    }
    if others.is_empty()
        || others.len() > 15
        || others.contains(&from)
        || others.iter().collect::<BTreeSet<_>>().len() != others.len()
    {
        return Err(TransactionError::InvalidParticipants);
    }
    let body = codec::to_bytes(&message).ok_or(TransactionError::Encoding)?;
    Ok(Proposal {
        id: format!(
            "{tick:016x}{from:08x}{sequence:016x}{:08x}{:08x}",
            random_gateway_id(),
            random_gateway_id()
        ),
        name: M::NAME.into(),
        participants: std::iter::once(from)
            .chain(others.iter().copied())
            .collect(),
        body,
        expires: tick + time::ticks_in(2_000),
    })
}

pub(crate) struct Prepared {
    pub proposal: String,
    pub change: Option<Entity>,
    pub leave: bool,
    pub deliveries: Vec<Envelope>,
}

#[derive(Default)]
pub(crate) struct Transactions {
    pub enabled: bool,
    pub prepared: BTreeMap<EntityId, Prepared>,
    pub proposals: Vec<Proposal>,
    pub votes: Vec<Vote>,
}

impl Transactions {
    pub fn exchange(&mut self, tick: u64, owned: Vec<EntityId>) -> Exchange {
        self.proposals.retain(|p| p.expires > tick);
        let proposals = std::mem::take(&mut self.proposals);
        let votes = std::mem::take(&mut self.votes);
        let watching = self
            .prepared
            .values()
            .map(|p| p.proposal.clone())
            .chain(votes.iter().map(|v| v.proposal.clone()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Exchange {
            tick,
            owned,
            watching,
            proposals,
            votes,
        }
    }
}
