# Flight Deck

Flight Deck is a small multiplayer 3D drone range. The browser renders with Three.js, and Worldmesh simulates movement, predicts your drone, interpolates the other drones, and sends each pilot a volume of nearby space.

## Run it

With Docker running, start the example from the repository root.

```sh
make flight
```

Open [Flight Deck](http://localhost:5174). Stop the stack with `Ctrl+C` or run `make flight-down` from another shell.

Use **W A S D** or the arrow keys to move, **E** to climb, and **Q** to descend. You can also hold the on-screen controls. Fly through the amber rings in order to complete the course.

Choose **Open second pilot** to join the same world in another tab. Keep one drone over the launch deck and climb with the other. The spatial cell changes as the drone crosses altitude 32. Once the drones are more than 7 tiles apart vertically, they leave each other's view. Descend to see both again. Switch **Prediction** off and on to compare interpolated snapshots and local prediction for your own drone. The correction count shows how often a server snapshot corrected your predicted position.

## Use it as a starter

- [Server and flight rules](server/src/lib.rs) configure the two stacked chunks and apply held thrust at the input's sub-step.
- [Browser movement](client/src/movement.ts) ports those rules to 32-bit floats. Run `npm run parity -w flight-client` after `npm install` to compare positions with Rust.
- [Browser client](client/src/main.ts) sends input only when it changes and renders each drone at `client.positionOf(id)`.
- [3D scene](client/src/scene.ts) maps Worldmesh's z axis to Three.js's y axis. The training course is tracked locally by each browser.

For a local client development server, start a gateway on port 8080, run `npm install` from the root, then run `npm run dev -w flight-client`. Set `FLIGHT_GATEWAY` to the gateway's HTTP origin for a different port. [Building a 3D world](https://ominousone.github.io/Worldmesh/guides/3d-worlds/)
