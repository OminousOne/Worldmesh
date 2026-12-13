use serde::Deserialize;
use worldmesh_sim::{Bundle, Stage, To, TransactionOutcome};

use super::*;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Balance(u8);
impl Component for Balance {
    const NAME: &'static str = "balance";
}

#[derive(Clone, Deserialize, Serialize)]
struct Order(EntityId, u8);
impl Component for Order {
    const NAME: &'static str = "order";
}

#[derive(Clone, Deserialize, Serialize)]
struct Transfer(u8);
impl Message for Transfer {
    const NAME: &'static str = "transfer";
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Results(Vec<(u8, bool, u8)>);
impl Component for Results {
    const NAME: &'static str = "results";
}

#[derive(Clone, Deserialize, Serialize)]
struct Deposit;
impl Message for Deposit {
    const NAME: &'static str = "deposit";
}

#[derive(Clone, Deserialize, Serialize)]
struct SendDeposit(EntityId);
impl Message for SendDeposit {
    const NAME: &'static str = "send_deposit";
}

fn setup(amount: u8) -> (TestWorld, Arc<MemoryStore>, EntityId, EntityId) {
    let mut world = World::new(WorldConfig::default());
    world
        .component::<Order>()
        .kind(
            "account",
            Bundle::new()
                .with(Balance::default())
                .with(Results::default()),
        )
        .saved("account")
        .kind("observer", Bundle::new())
        .join(|_| Spawn::new("observer", 0.0, 0.0))
        .system_for::<Order>(Stage::Last, |me| {
            let order = me.remove::<Order>().unwrap();
            me.transaction(&[order.0], Transfer(order.1)).unwrap();
        })
        .command(|me, cmd: &SendDeposit| {
            me.send_reliable(To::Entity(cmd.0), Deposit);
        })
        .action(|me, _: &Deposit, _| {
            me.get_mut::<Balance>().unwrap().0 += 1;
        })
        .transaction(|entity, amount: &Transfer, context| {
            let buyer = context.proposer == entity.id;
            let Some(balance) = entity.get_mut::<Balance>() else {
                return false;
            };
            let amount = if buyer {
                balance.0.checked_sub(amount.0)
            } else {
                balance.0.checked_add(amount.0)
            };
            let Some(amount) = amount else {
                return false;
            };
            balance.0 = amount;
            true
        })
        .transaction_result(|me, proposal: &Transfer, outcome, context| {
            assert_eq!(me.id, context.proposer);
            assert_eq!(context.participants.len(), 2);
            let balance = me.get::<Balance>().unwrap().0;
            me.get_mut::<Results>().unwrap().0.push((
                proposal.0,
                outcome == TransactionOutcome::Committed,
                balance,
            ));
        });
    let mut w = TestWorld::new(world, 3, 2);
    let store = Arc::new(MemoryStore::default());
    w.save_to(store.clone());
    let b = w.spawn_in(2, Spawn::new("account", 2.0, 0.0));
    let a = w.spawn_in(
        1,
        Spawn::new("account", 0.0, 0.0)
            .with(Balance(10))
            .with(Order(b, amount)),
    );
    (w, store, a, b)
}

fn balances(w: &TestWorld, a: EntityId, b: EntityId) -> (u8, u8) {
    let balance = |id| w.entity(id).unwrap().get::<Balance>().unwrap().0;
    (balance(a), balance(b))
}

#[test]
fn both_changes_commit_when_a_participant_hands_off_on_a_lossy_bus() {
    let (mut w, _, a, b) = setup(3);
    w.lose(30);
    w.step();
    w.hand_off(b, 3);
    w.run(30);
    assert_eq!(w.group_of(b), Some(3));
    assert_eq!(balances(&w, a, b), (7, 3));
    w.restart();
    assert_eq!(balances(&w, a, b), (7, 3));
}

#[test]
fn an_entity_already_in_flight_can_take_part_after_it_arrives() {
    let (mut w, _, a, b) = setup(3);
    w.hand_off(b, 3);
    w.step();
    assert_eq!(w.group_of(b), None);
    w.run(8);
    assert_eq!(w.group_of(b), Some(3));
    assert_eq!(balances(&w, a, b), (7, 3));
}

#[test]
fn a_rejection_discards_the_other_groups_prepared_change() {
    let (mut w, _, a, b) = setup(11);
    w.run(8);
    assert_eq!(balances(&w, a, b), (10, 0));
    w.restart();
    assert_eq!(balances(&w, a, b), (10, 0));
}

#[test]
fn a_group_dying_without_a_durable_vote_aborts_the_exchange() {
    let (mut w, _, a, b) = setup(3);
    w.run(2);
    let mut group = w.groups.remove(&2).unwrap();
    assert_eq!(
        group.transaction_exchange(w.tick + 1).unwrap().votes.len(),
        1
    );
    drop(group);
    w.run_ms(3_000);
    assert_eq!(w.entity(a).unwrap().get::<Balance>().unwrap().0, 10);
    w.restart();
    assert_eq!(balances(&w, a, b), (10, 0));
}

#[test]
fn a_group_dying_after_a_durable_vote_cannot_lose_half_the_commit() {
    let (mut w, store, a, b) = setup(3);
    w.run(2);
    let mut group = w.groups.remove(&2).unwrap();
    let vote = group.transaction_exchange(w.tick + 1).unwrap();
    assert_eq!(vote.votes.len(), 1);
    futures::executor::block_on(store.exchange(vote)).unwrap();
    drop(group);
    w.run(8);
    assert_eq!(w.entity(a).unwrap().get::<Balance>().unwrap().0, 7);
    w.restart();
    assert_eq!(balances(&w, a, b), (7, 3));
}

#[test]
fn reliable_actions_wait_for_a_prepared_entity_and_land_once() {
    let (mut w, _, a, b) = setup(3);
    let player = w.join_in(3, 1);
    w.step();
    w.command(player, SendDeposit(b));
    w.run(2);
    assert_eq!(balances(&w, a, b), (10, 0));
    w.run(8);
    assert_eq!(balances(&w, a, b), (7, 4));
}

#[test]
fn the_proposer_gets_one_result_with_the_committed_data_after_a_handoff() {
    let (mut w, _, a, b) = setup(3);
    w.lose(30);
    w.hand_off(a, 3);
    w.run(30);
    assert_eq!(w.group_of(a), Some(3));
    assert_eq!(balances(&w, a, b), (7, 3));
    assert_eq!(
        w.entity(a).unwrap().get::<Results>().unwrap().0,
        [(3, true, 7)]
    );
    assert!(w.entity(b).unwrap().get::<Results>().unwrap().0.is_empty());
}

#[test]
fn the_proposer_gets_one_abort_result() {
    let (mut w, _, a, b) = setup(11);
    w.run(30);
    assert_eq!(balances(&w, a, b), (10, 0));
    assert_eq!(
        w.entity(a).unwrap().get::<Results>().unwrap().0,
        [(11, false, 10)]
    );
}

fn recover_in_a_surviving_group(w: &mut TestWorld, store: &MemoryStore, id: EntityId) {
    let saved = futures::executor::block_on(store.recover(vec![id], w.tick)).unwrap();
    assert_eq!(w.groups.get_mut(&3).unwrap().restore(saved, w.tick), 1);
}

#[test]
fn a_restored_participant_uses_its_checkpoint_when_the_trade_was_interrupted() {
    let (mut w, store, a, b) = setup(3);
    w.run(2);
    drop(w.groups.remove(&2).unwrap());
    recover_in_a_surviving_group(&mut w, &store, b);
    w.run(8);
    assert_eq!(w.group_of(b), Some(3));
    assert_eq!(balances(&w, a, b), (10, 0));
    assert_eq!(
        w.entity(a).unwrap().get::<Results>().unwrap().0,
        [(3, false, 10)]
    );
}

#[test]
fn a_restored_participant_observes_a_durable_commit_after_the_other_group_continues() {
    let (mut w, store, a, b) = setup(3);
    w.run(2);
    let mut group = w.groups.remove(&2).unwrap();
    let vote = group.transaction_exchange(w.tick + 1).unwrap();
    futures::executor::block_on(store.exchange(vote)).unwrap();
    drop(group);
    w.run(8);
    recover_in_a_surviving_group(&mut w, &store, b);
    w.run(4);
    assert_eq!(w.group_of(b), Some(3));
    assert_eq!(balances(&w, a, b), (7, 3));
    assert_eq!(
        w.entity(a).unwrap().get::<Results>().unwrap().0,
        [(3, true, 7)]
    );
}
