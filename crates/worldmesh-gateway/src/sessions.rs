use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{oneshot, Notify};
use worldmesh_core::protocol::{
    EntityId, PlayerArrival, SessionChange, SessionOwner, SessionRequest, SessionResult,
    SessionStart,
};
use worldmesh_core::time;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConnId(pub u64);

pub(crate) struct LocalSession {
    pub id: EntityId,
    pub owner: SessionOwner,
    pub at: (f32, f32, f32),
    pub kick: Arc<Notify>,
    away_until: Option<u64>,
}

enum Release {
    Working,
    Done {
        at: (f32, f32, f32),
        left: bool,
        sent: Instant,
    },
}

pub(crate) enum Revoked {
    Begin(Option<LocalSession>),
    Working,
    Done { at: (f32, f32, f32), left: bool },
    Stale,
}

#[derive(Default)]
pub(crate) struct Sessions {
    by_account: BTreeMap<String, LocalSession>,
    waiting: BTreeMap<SessionOwner, oneshot::Sender<SessionResult>>,
    releases: BTreeMap<SessionOwner, Release>,
    connections: u64,
}

impl Sessions {
    pub fn connection(&mut self) -> ConnId {
        self.connections += 1;
        ConnId(self.connections)
    }

    pub fn wait(&mut self, owner: SessionOwner) -> oneshot::Receiver<SessionResult> {
        let (tx, rx) = oneshot::channel();
        self.waiting.insert(owner, tx);
        rx
    }

    pub fn reply(&mut self, owner: SessionOwner, result: SessionResult) {
        if let Some(tx) = self.waiting.remove(&owner) {
            let _ = tx.send(result);
        }
    }

    pub fn start(
        &mut self,
        account: String,
        owner: SessionOwner,
        id: EntityId,
        at: (f32, f32, f32),
        kick: Arc<Notify>,
    ) -> bool {
        if self.releases.contains_key(&owner) || self.by_account.contains_key(&account) {
            return false;
        }
        self.by_account.insert(
            account,
            LocalSession {
                id,
                owner,
                at,
                kick,
                away_until: None,
            },
        );
        true
    }

    pub fn away(&mut self, account: &str, owner: SessionOwner, at: (f32, f32, f32), until: u64) {
        if let Some(session) = self
            .by_account
            .get_mut(account)
            .filter(|s| s.owner == owner)
        {
            session.at = at;
            session.away_until = Some(until);
        }
    }

    pub fn revoke(&mut self, account: &str, owner: SessionOwner, id: EntityId) -> Revoked {
        if self
            .by_account
            .get(account)
            .is_some_and(|s| s.id != id || s.owner != owner)
        {
            return Revoked::Stale;
        }
        match self.releases.get(&owner) {
            Some(Release::Done { at, left, .. }) => {
                return Revoked::Done {
                    at: *at,
                    left: *left,
                }
            }
            Some(Release::Working) => return Revoked::Working,
            None => {}
        }
        self.reply(owner, SessionResult::Superseded);
        self.releases.insert(owner, Release::Working);
        Revoked::Begin(self.by_account.remove(account))
    }

    pub fn released(&mut self, owner: SessionOwner, at: (f32, f32, f32), left: bool) {
        self.releases.insert(
            owner,
            Release::Done {
                at,
                left,
                sent: Instant::now(),
            },
        );
    }

    pub fn reports(&mut self) -> Vec<SessionRequest> {
        // Keep a revocation longer than any pending connection can wait for its grant.
        self.releases.retain(|_, status| match status {
            Release::Working => true,
            Release::Done { sent, .. } => sent.elapsed() < Duration::from_secs(30),
        });
        self.by_account
            .iter()
            .map(|(account, s)| SessionRequest {
                account: account.clone(),
                owner: s.owner,
                change: s.away_until.map_or(SessionChange::Attached, |until_ms| {
                    SessionChange::Away {
                        until_ms,
                        x: s.at.0,
                        y: s.at.1,
                        z: s.at.2,
                    }
                }),
            })
            .collect()
    }

    pub fn drained(&self) -> bool {
        self.by_account.is_empty()
            && self
                .releases
                .values()
                .all(|r| matches!(r, Release::Done { .. }))
    }
}

pub(crate) fn owner(gateway: u32, connection: ConnId) -> SessionOwner {
    SessionOwner {
        since_ms: time::world_ms(),
        gateway,
        connection: connection.0,
    }
}

pub(crate) fn arrival(start: SessionStart, generation: u32) -> PlayerArrival {
    match (start, generation) {
        (SessionStart::Fresh, _) => PlayerArrival::Spawned,
        (SessionStart::Saved, 1) => PlayerArrival::Restored,
        _ => PlayerArrival::Resumed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(gateway: u32, connection: u64, since_ms: u64) -> SessionOwner {
        SessionOwner {
            gateway,
            connection,
            since_ms,
        }
    }

    fn kick() -> Arc<Notify> {
        Arc::new(Notify::new())
    }

    #[test]
    fn the_first_saved_claim_joins_and_a_later_takeover_resumes() {
        assert!(matches!(
            arrival(SessionStart::Saved, 1),
            PlayerArrival::Restored
        ));
        assert!(matches!(
            arrival(SessionStart::Saved, 2),
            PlayerArrival::Resumed
        ));
        assert!(matches!(
            arrival(SessionStart::Live, 2),
            PlayerArrival::Resumed
        ));
        assert!(matches!(
            arrival(SessionStart::Fresh, 2),
            PlayerArrival::Spawned
        ));
    }

    #[test]
    fn an_old_connections_cleanup_cannot_mark_its_replacement_away() {
        let mut sessions = Sessions::default();
        let old = connection(1, 1, 100);
        let new = connection(1, 2, 101);
        assert!(sessions.start("ada".into(), old, 7, (3.0, 4.0, 5.0), kick()));
        assert!(matches!(
            sessions.revoke("ada", old, 7),
            Revoked::Begin(Some(_))
        ));
        sessions.released(old, (3.0, 4.0, 5.0), false);
        assert!(sessions.start("ada".into(), new, 7, (3.0, 4.0, 5.0), kick()));
        sessions.away("ada", old, (0.0, 0.0, 0.0), 5000);
        let reports = sessions.reports();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].owner, new);
        assert!(matches!(reports[0].change, SessionChange::Attached));
    }

    #[test]
    fn a_delayed_revocation_of_a_previous_connection_keeps_the_current_one() {
        let mut sessions = Sessions::default();
        let old = connection(1, 2, 100);
        let new = connection(1, 3, 105);
        assert!(sessions.start("ada".into(), new, 7, (1.0, 2.0, 3.0), kick()));
        assert!(matches!(sessions.revoke("ada", old, 7), Revoked::Stale));
        assert_eq!(sessions.reports()[0].owner, new);
    }

    #[test]
    fn a_revocation_stops_reports_and_rejects_a_grant_that_arrives_late() {
        let mut sessions = Sessions::default();
        let old = connection(1, 1, 100);
        let notify = kick();
        assert!(sessions.start("ada".into(), old, 7, (3.0, 4.0, 5.0), notify.clone()));
        sessions.away("ada", old, (12.0, 9.0, 20.0), 123);
        assert!(matches!(
            sessions.reports()[0].change,
            SessionChange::Away { until_ms: 123, .. }
        ));
        match sessions.revoke("ada", old, 7) {
            Revoked::Begin(Some(old)) => {
                assert_eq!(old.at, (12.0, 9.0, 20.0));
                assert!(Arc::ptr_eq(&old.kick, &notify));
            }
            _ => panic!("the holding gateway releases the entity"),
        }
        assert!(sessions.reports().is_empty());
        assert!(matches!(sessions.revoke("ada", old, 7), Revoked::Working));
        sessions.released(old, (12.0, 9.0, 20.0), false);
        assert!(sessions.drained());
        assert!(!sessions.start("ada".into(), old, 7, (0.0, 0.0, 0.0), kick()));
    }
}
