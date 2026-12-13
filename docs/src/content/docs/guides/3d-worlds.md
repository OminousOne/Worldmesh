---
title: Building a 3D world
description: Configure a 3D world and use depth in spatial queries, actions, and browser snapshots.
---

Use `WorldConfig::new_3d(width, height, depth)` for a 3D world. Positions are floating-point tile coordinates on all three axes, from zero up to each dimension. Use z for altitude and map it to your renderer's up axis. Your game supplies movement, collision, camera, and rendering.

## Try the character controller

From the repository root, run `make character` with Docker running, then open [Traversal Yard](http://localhost:5174). Walk with **W A S D**, jump with **Space**, and drag the scene to orbit. Try walking up the stairs and jumping the low barrier. Choose **Open second player** to see another character move in the same yard. The **Prediction** toggle switches between local prediction and interpolated snapshots for your own character. [Example source and controls](https://github.com/OminousOne/Worldmesh/tree/main/examples/character)

The example implements gravity, jumping, steps, and solid obstacles in game code on the Server Entity Group. It sends the static collision boxes in the welcome message so the browser can draw the same yard and run the same controller for prediction.

## Configure your world

```rust
use worldmesh::{Bundle, Spawn, ViewShape, World, WorldConfig};

fn world() -> World {
    let config = WorldConfig {
        view: ViewShape::Box {
            half_w: 20.0,
            half_h: 20.0,
            half_d: 12.0,
        },
        ..WorldConfig::new_3d(128, 128, 64)
    };
    let mut world = World::new(config);
    world.kind("drone", Bundle::new());
    world.join(|_| Spawn::new_3d("drone", 32.0, 32.0, 8.0));
    world
}
```

Systems read and write `me.x`, `me.y`, and `me.z`. `me.position()` returns all three coordinates, and `me.position_at_3d(tick)` looks back through the position history. Handoffs and checkpoints retain z. Rows saved before 3D support load at z = 0.

## Visibility and queries

Spatial Layer Cells own volumes made of cube-shaped chunks. A `ViewShape::Box` sets how far players can see from their entity on each axis. Visibility follows that box through the world as the player moves. `Rect` and `Iso` views cover the full depth at their x/y footprint.

- `me.query(r)` and `me.nearby(r)` use a sphere in 3D. Other groups' entities arrive through the usual query results and carry `Nearby::z`.
- `To::Area3d { x, y, z, r }` sends to a sphere around an explicit point. `To::Area { x, y, r }` centers the sphere at the sending entity's z. A receiver can read the center and radius with `incoming.area_3d()`.
- `me.emit(event)` uses the entity's full position. Use `me.emit_at_3d(x, y, z, event)` to emit at another point. `me.emit_at(x, y, event)` uses the emitter's z.

## Browser client

`@worldmesh/client` carries z in snapshots and interpolates it in `client.positionOf(id)`. For prediction, read z in your `PredictionRules.fromServer` and return it from `PredictionRules.position`. A missing z in a raw JSON snapshot means zero. Upgrade the browser client before using 3D compact snapshots. [Protocol reference](/Worldmesh/reference/protocol/)

For planar games, `WorldConfig::default()` still selects 2D. In a Rust `WorldConfig` literal that lists every field, set `depth: 0` to select 2D. `Spawn::new(kind, x, y)` starts an entity at z = 0.
