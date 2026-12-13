# Traversal Yard

Traversal Yard is a multiplayer third-person character controller. Walk up the stairs, jump the low barrier, and cross the gap between the raised platforms. Two browser tabs join the same yard.

## Run it

With Docker running, start the example from the repository root.

```sh
make character
```

Open [Traversal Yard](http://localhost:5174). Move with **W A S D** or the arrow keys and jump with **Space**. Drag the scene to orbit the camera. Movement follows the camera's direction. You can also hold the on-screen controls.

Choose **Open second player** to see both characters move. Each player predicts their own controller and sees the other player through interpolated snapshots. Use **Prediction** to compare how your own character looks with and without prediction. The telemetry shows your height, ground contact, and Spatial Layer Cell as you move.

Stop the stack with `Ctrl+C` or run `make character-down`.

## Use it as a starter

- [Rust controller](server/src/lib.rs) applies the movement input at its Worldmesh sub-step. It uses a kinematic body with a square footprint, axis-by-axis horizontal collision, step-up for short ledges, and vertical collision for landings and ceilings. Holding jump produces one jump until the key is released and pressed again.
- The server sends the yard's static collision boxes with `World::welcome`. The [scene](client/src/scene.ts) draws those boxes, so the rendered stairs, platforms, and barriers line up with the collision geometry. Worldmesh's z axis maps to the renderer's y axis.
- [Browser movement](client/src/movement.ts) mirrors the controller for prediction. The visible `Motion` component carries vertical velocity and ground contact so the browser can resume from an authoritative snapshot. Run `npm run parity -w character-client` after `npm install` to compare Rust and TypeScript positions and velocities bit for bit.
- [Browser client](client/src/main.ts) turns camera-relative input into world directions and draws each character at `client.positionOf(id)`.

For local client development, start a gateway on port 8080, run `npm install` from the root, then run `npm run dev -w character-client`. Set `CHARACTER_GATEWAY` to the gateway's HTTP origin for a different port. [Building a 3D world](https://ominousone.github.io/Worldmesh/guides/3d-worlds/)
