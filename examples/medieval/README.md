# Medieval example

The isometric Pixi and 3D Three.js clients use the same multiplayer game. Both have the walled town, swords, bows, fireballs, fighting bots, respawns, bot trading, and the Worldmesh debug panel.

From the repository root with Docker running:

| Command | Play | Stop |
| --- | --- | --- |
| `make example` | [Isometric](http://localhost:5173) | `make down` |
| `make example-3d` | [3D](http://localhost:5174/3d.html) | `make down-3d` |

Both stacks run their own NATS and Postgres. Bots are saved in Postgres and come back after a restart.

Vite reloads the client when you edit its source. Run the launch command again after changing the Rust server. If a Traversal Yard tab is still open, navigate to the 3D link above to load the medieval client.

## Controls

- **WASD**, arrows, or hold the left mouse button to walk.
- **Right-click** to aim at another unit. Attacks repeat while the target is in range.
- **Q** switches between sword and bow, **F** launches a fireball at the cursor, and **Escape** clears the target.
- In 3D, drag with the middle mouse button to orbit and scroll to zoom.

Use **Combat and bots** in the debug panel to choose a bot mode, spawn and clear bots, or trade between two visible bots. **M** opens metrics, **B** opens bus traffic and action traces, and **O**, **L**, **N**, **V**, and **G** toggle group colors, Spatial Layer Cell ownership, spatial queries, your view and minimap, and raw-position ghosts.

## How the two versions share code

The same [Rust server](server/src/lib.rs) registers the game rules in both modes. The 3D stack sets `MEDIEVAL_3D=1` so it uses volumetric chunks, a box view, and 3D snapshots. Gameplay takes place on the same tile map, with units walking at z = 0. The 3D renderer turns the wall tiles into stone walls.

Both clients share [movement prediction and game types](client/src/game.ts), [combat and bot controls](client/src/combat-ui.ts), and `@worldmesh/debug`. The [3D overlays](client/src/three/overlays.ts) use each entity's z and the assignments' `chunks_z`. The minimap shows the player's current layer.

[Debug panel guide](https://ominousone.github.io/Worldmesh/guides/debug-panel/)
