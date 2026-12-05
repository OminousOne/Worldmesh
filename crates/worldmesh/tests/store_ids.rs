//! `worldmesh-store` mirrors the protocol's id boundary instead of depending on it: players'
//! entities are the ones below it, and those are the ones its index leaves out.

#[test]
fn the_store_agrees_with_the_protocol_on_where_spawned_ids_start() {
    assert_eq!(
        worldmesh::store::SPAWNED_ID_START,
        worldmesh::protocol::SPAWNED_ID_START
    );
}
