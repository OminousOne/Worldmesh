#[tokio::main]
async fn main() -> anyhow::Result<()> {
    worldmesh::run(worldmesh_flight::world()).await
}
