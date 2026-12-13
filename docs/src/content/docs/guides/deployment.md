---
title: Running a world
description: The processes to run, how they find each other, where saved entities live, and what to watch.
---

A world is NATS plus four kinds of process, all from your game's one binary, and a database if it saves entities:

| Process | How many | Notes |
| --- | --- | --- |
| NATS | 1, or a cluster of any size | Port 4222. Turn on monitoring (`-m 8222`): the gateway can show it in the metrics. See [Scaling the bus](#scaling-the-bus). |
| Orchestrator | 1 active, optional standbys with Postgres | Starts with `--groups` and `--spatial` in use |
| Group processes | Any number | Each runs as many Server Entity Groups as the orchestrator asks for |
| Spatial Layer Cells | Any number | One cell per process. Run a few more than you use, to scale into. |
| Gateways | Any number, down to one per player | Each holds its players' WebSockets. Put them behind a load balancer. |
| Postgres | 1 database per world, if it saves | Groups and the orchestrator connect to it. See [Saving](#saving). |

Group processes, cells and gateways pick their own ids, so you can run any number of copies of each role. Every process needs the same world bus and `TICK_HZ`. The commands below use a local development bus.

```sh
export NATS_URL=nats://nats:4222 TICK_HZ=10
my-game orchestrator --groups 4 --spatial 4
my-game group      # as many as you like
my-game spatial    # as many as you like
my-game gateway --listen 0.0.0.0:8080 --nats-monitor nats:8222
```

`examples/medieval/docker-compose.yml` is a complete setup to start from, and `examples/medieval/Dockerfile` builds one image for every role. Every option is in [Configuration and CLI](/Worldmesh/reference/configuration/).

## Secure the bus

The [example NATS policy](https://github.com/OminousOne/Worldmesh/blob/main/examples/nats/secure.conf) uses TLS and a separate user for each Worldmesh role. NATS enforces the publish and subscribe lists on the server. The orchestrator publishes group administration commands, and gateways publish player departures on their own subject. The policy grants access at the role level, so instances within a role share its subject permissions. [NATS authorization](https://docs.nats.io/learn/security/authorization)

Put the server certificate chain and private key where NATS can read them. Choose a private listener and inject the four password values named in the policy through the server's environment. NATS accepts bcrypt hashes for those server values. Each role receives its matching password from its secret store. For a world on one host, use `WORLDMESH_NATS_HOST=127.0.0.1`. Use the server's private interface address when the roles run on other hosts. [NATS authentication](https://docs.nats.io/learn/security/authentication-basics)

```sh
export WORLDMESH_NATS_HOST=127.0.0.1
export WORLDMESH_NATS_CERT_FILE=/etc/nats/tls/server.pem
export WORLDMESH_NATS_KEY_FILE=/etc/nats/tls/server-key.pem
nats-server -c examples/nats/secure.conf
```

In each game service, choose an address covered by the certificate and set the matching user and password. The shell example uses a private CA, a certificate valid for `localhost`, and the four plaintext passwords already injected in the shell. [NATS TLS](https://docs.nats.io/learn/security/encryption)

```sh
export NATS_URL=tls://localhost:4222 NATS_REQUIRE_TLS=true
export NATS_CA_FILE=/etc/worldmesh/tls/ca.pem

NATS_USER=worldmesh-orchestrator NATS_PASSWORD="$WORLDMESH_NATS_ORCHESTRATOR_PASSWORD" my-game orchestrator
NATS_USER=worldmesh-group NATS_PASSWORD="$WORLDMESH_NATS_GROUP_PASSWORD" my-game group
NATS_USER=worldmesh-spatial NATS_PASSWORD="$WORLDMESH_NATS_SPATIAL_PASSWORD" my-game spatial
NATS_USER=worldmesh-gateway NATS_PASSWORD="$WORLDMESH_NATS_GATEWAY_PASSWORD" my-game gateway
```

With NATS JWT credentials, give each role its own `.creds` file through `NATS_CREDENTIALS_FILE` and apply the same subject permissions to those users. Match the policy's subject prefix to the [bus protocol version](/Worldmesh/reference/protocol/#versioning-the-nats-bus) of the deployed build. [NATS authentication](https://docs.nats.io/learn/security/authentication-basics)

## Scaling the bus

The bus scales horizontally. Run NATS as a [cluster](https://docs.nats.io/running-a-nats-service/configuration/clustering) of as many servers as you need, and give every process the cluster's addresses:

```sh
export NATS_URL=nats://nats-1:4222,nats://nats-2:4222,nats://nats-3:4222
```

- **Processes spread out.** Each connects to one of the listed servers at random. Without a client TLS requirement the client can also learn more server addresses from NATS. For a secured cluster, list each eligible client endpoint in `NATS_URL`.
- **A server can stop.** Its processes move to another server and carry on. We test this by stopping one of three servers mid-game: every process moves over and the game carries on.
- **Traffic is split by subject.** Almost everything Worldmesh sends is addressed to one process: one entity, one group, one cell or one gateway. NATS carries each message only to the servers with a subscriber for it, so each server handles only its share.
- **Regions.** For a world served from several places, NATS [superclusters](https://docs.nats.io/running-a-nats-service/configuration/gateways) join clusters, and send across only what the other side subscribes to.

A few subjects reach every process of a role: assignments, where players are looking, and actions sent to everyone. They're small, or rare, or both.

Configure TLS for the NATS cluster routes as well as the client listener when securing a cluster. NATS configures TLS separately for each connection type. [NATS TLS](https://docs.nats.io/learn/security/encryption)

## Orchestrator failover

Start two or more orchestrators on the same NATS bus with the same `STORE_URL`. One holds the Postgres leadership lock. The rest wait to acquire it. Run them on separate hosts if you need to survive a host failure.

The active orchestrator records its assignment, player ID allocations, and outstanding placements in Postgres. A standby takes over after the old database session ends, then checks the groups’ heartbeats before replaying pending work. The groups keep simulating while placement waits. Use one orchestrator for a world without Postgres.

## Rolling restarts

Use rolling restarts for builds with the same [bus protocol version](/Worldmesh/reference/protocol/#versioning-the-nats-bus) and compatible game registrations. When the bus version changes, drain and stop the old roles, apply the new NATS permissions, and start all roles on the new version. Follow the same cutover when upgrading from an unversioned Worldmesh build.

Start replacement capacity before sending `SIGTERM`, and wait for each process to exit before removing the next one.

- **Group hosts** stop taking placements. As their entities hand off, they continue forwarding actions, retrying unconfirmed spawns, and writing saves. A host with live entities waits for another host to take them.
- **Spatial Layer Cells** wait for reassignment, forward area actions that still arrive on their old subjects, and finish their outstanding deliveries. The last cell waits for a replacement.
- **Gateways** stop accepting connections. Existing WebSockets and their command and input retries stay up. The gateway exits after the sockets close and local reconnect grace periods end. Named players who reconnect through a replacement gateway can resume their live session.
- **The active orchestrator** finishes publishing its control work and releases the leadership lock. A running standby can take over.

Allow time for drains in your process supervisor. An immediate kill uses crash recovery instead.

## Saving

If your game marks kinds as [saved](/Worldmesh/concepts/saving/), give the groups and the orchestrator a Postgres database:

```sh
export STORE_URL=postgres://worldmesh:secret@db:5432/my_world
```

- **One database per world.** The table, `worldmesh_entities`, is created on first connect.
- **TLS** follows the URL's `sslmode`: `prefer` (the default) uses it when the server offers it, `sslmode=require` insists on it, and `sslmode=disable` turns it off. Certificates are checked against the system's trusted roots.
- **The database can go away.** The world keeps running, and writes wait and are retried. Anything not yet written when a group process stops is lost, up to `--save-every-ms` of changes per entity.
- **Starting fresh** means emptying the table (`TRUNCATE worldmesh_entities`) before the world starts.
- **Backups** are ordinary Postgres backups, like `pg_dump`.

## In production

:::danger
Never pass `--allow-debug` to a public gateway. It lets any connected player rescale the world and add fake lag or loss.
:::

- **Clocks**: every process works out the current tick from its system clock, so keep hosts in sync with NTP. A host a few ms off delivers a few ms early or late; one a whole tick off makes its groups lag.
- **Network**: groups and cells only talk to NATS, and groups and the orchestrator to Postgres if the world saves. Only gateways need to be reachable from outside.
- **Secrets**: `STORE_URL` holds the database password. Pass it as a secret, not in a committed file.
- **Health**. Every process has a [probe and metrics listener](#probes-and-metrics). Gateways also answer `GET /health` on the player listener.
- **Routing**. Any gateway on the same world can resume a named player’s [session](/Worldmesh/reference/world/#sessions). If a gateway crashes, the orchestrator removes its entities after it times out. Named players can then reclaim any saved character from Postgres.
- **Logs**: `RUST_LOG=info`, the default, logs registrations, assignments, handoffs and warnings. `RUST_LOG=worldmesh=debug` adds per-tick detail.

## Probes and metrics

Every role starts an HTTP listener for observability before it connects to NATS. The default `127.0.0.1:0` picks a free loopback port and logs the address as `observability endpoint listening`. For a fixed scrape target, set `OBSERVABILITY_LISTEN` or pass `--observability-listen` before the role. Give processes sharing a host separate ports.

| Endpoint | Response |
| --- | --- |
| `GET /health` | HTTP 200 while the process can answer probes, including during startup and draining. |
| `GET /ready` | HTTP 200 when the process is connected to NATS and ready for its role. HTTP 503 with a reason while it is waiting, disconnected, or draining. |
| `GET /metrics` | Prometheus text metrics for this process. |

Readiness follows the role's work. The gateway needs a current assignment with a Server Entity Group and Spatial Layer Cell accepting work, plus an initial allocation of player IDs. Group hosts and cells need a current assignment, including when they have spare capacity. An active orchestrator becomes ready after its startup or takeover grace period. A standby is ready while it can check for the leadership lease. Roles become unready when they stop seeing fresh world state for three seconds, lose the NATS connection, or begin draining.

Point Prometheus at each process's observability address on your monitoring network. The metrics include:

- `worldmesh_ready` and `worldmesh_nats_connected` for probe and connection state.
- `worldmesh_entities` for simulated or tracked entities and `worldmesh_players` for gateway connections.
- `worldmesh_bus_bytes_total` and `worldmesh_bus_messages_total`, split by direction, plus the corresponding WebSocket totals.
- `worldmesh_tick_duration_seconds_sum` and `worldmesh_tick_duration_seconds_count` for cumulative tick time and count. `worldmesh_tick_duration_seconds_max` reports the longest tick in the last reporting interval.
- `worldmesh_actions_delivered_total`, `worldmesh_handoffs_total`, `worldmesh_delivery_retries_total`, and `worldmesh_delivery_timeouts_total` for simulation and reliable delivery work.

Use `rate(worldmesh_tick_duration_seconds_sum[5m]) / rate(worldmesh_tick_duration_seconds_count[5m])` for mean tick time in seconds. Scrapes read the counters independently of the debug panel's reporting intervals. [Prometheus exposition format](https://prometheus.io/docs/instrumenting/exposition_formats/)

## What to watch

Every process publishes its numbers once a second: CPU, memory, bus and WebSocket traffic, entities, tick time and load, actions, handoffs, spatial queries, views and entities saved. Gateways pass them on to players with the debug panel open, and its metrics view shows the last minute.

The number to watch is each group's and cell's **load**: the share of each tick it spends working. Past about 50%, add groups or cells.

## Not there yet

A world without a [`connect` function](/Worldmesh/reference/world/#connections) lets in anyone who can reach a gateway. Write one before you put a gateway on the internet. The [gateway's size and rate limits](/Worldmesh/reference/configuration/#gateway) apply to each upgraded socket. If your game sends large messages or many inputs in a tick, set those limits for its traffic.

Scaling is manual. The [issues](https://github.com/OminousOne/Worldmesh/issues) track what's next.
