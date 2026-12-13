---
title: Run the example
description: Start the medieval example world with Docker and look around with the debug panel.
---

The medieval example is a complete game on Worldmesh: a walled town, swords, bows, fireballs, and bots that wander, pick fights and fight back. It's the quickest way to see what the library does.

## Start it

### With Docker

From the repository root:

```sh
make example
```

This starts NATS, Postgres, the orchestrator, two group processes, three Spatial Layer Cells, a gateway and the client. Open [localhost:5173](http://localhost:5173). Open a second tab for a second player.

Stop it with `make down`. Bots are saved, so they're there again next time. To start the next run fresh, stop it with `docker compose -f examples/medieval/docker-compose.yml down -v` instead.

### Without Docker

You need Rust 1.87 or newer, Node 22, and a [NATS server](https://docs.nats.io/running-a-nats-service/introduction/installation) on port 4222. To save bots too, have a Postgres database and add `--store postgres://user:password@localhost/medieval` before the role on the orchestrator and group lines.

```sh
cargo build --release -p medieval
M=target/release/medieval
$M orchestrator --groups 2 --spatial 2 &
$M group & $M group &
$M spatial & $M spatial & $M spatial &
$M gateway --listen 0.0.0.0:8080 --allow-debug &

npm install
npm run dev -w medieval-client
```

## Play

| Key | What it does |
| --- | --- |
| <kbd>W</kbd> <kbd>A</kbd> <kbd>S</kbd> <kbd>D</kbd> or arrows | Walk. You can also hold the left mouse button. |
| Right-click | Target a unit. Your weapon keeps firing while it's in reach. |
| <kbd>Q</kbd> | Switch between sword and bow |
| <kbd>F</kbd> | Throw a fireball at the cursor |
| <kbd>Esc</kbd> | Drop your target |

## Look inside

![The medieval example: units ringed in the color of the group simulating them, a log of hits across groups, and the debug panel on the right.](../../../assets/screens/example.jpg)

The panel on the right is `@worldmesh/debug`. Try these:

1. Under **Combat and bots**, spawn 200 bots that pick fights. A hit between units in different groups shows an orange note (`Group 1 → Group 2`): the arrow crossed the bus and still landed one tick later.
2. Raise **Groups** to 4. Entities are re-split and handed off live. Their rings change color and nobody stops moving.
3. Raise **Spatial Layer Cells** and watch the areas shaded on the ground re-split. Nothing is handed off: groups just report to the new owners.
4. Press <kbd>B</kbd> for the bus view: every process around NATS, and every message between them.
5. Set **Fake lag** on your own group to 300 ms. Your unit still answers your keys at once (that's prediction), and the rest of the world keeps its pace.
6. Press <kbd>M</kbd> for CPU, memory and traffic per process.
7. Hurt a few bots, wait 10 seconds, then `make down` and `make example` again. They're back where they were, still hurt: they're [saved](/Worldmesh/concepts/saving/) in Postgres.

With Postgres running, put two bots in view and click **Trade between two visible bots** under **Combat and bots**. One bot buys an apple from the other for one coin. The log shows the new balances when the [transaction](/Worldmesh/concepts/entities-and-actions/#transactions) commits.

The [debug panel guide](/Worldmesh/guides/debug-panel/) lists every control.
