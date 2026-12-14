//! One binary for every process of the world: `medieval orchestrator`, `medieval group`,
//! `medieval spatial`, `medieval gateway` (see `--help`).

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let world = if std::env::var("MEDIEVAL_3D").as_deref() == Ok("1") {
        medieval::world_3d()
    } else {
        medieval::world()
    };
    worldmesh::run(world).await
}
