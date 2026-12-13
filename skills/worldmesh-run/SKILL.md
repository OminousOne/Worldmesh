---
name: worldmesh-run
description: Run, scale and troubleshoot a Worldmesh world. Use when starting the processes (orchestrator, group, spatial, gateway) with NATS and Postgres, writing Docker or compose files for them, scaling groups and Spatial Layer Cells, saving entities across restarts, or reading the stats and debug panel to find a problem.
---

# Running a Worldmesh world

A world is NATS plus four roles, all from the game's one binary (`worldmesh::run(game)` reads the command line), and Postgres if the game saves kinds (`world.saved`). Docs: https://ominousone.github.io/Worldmesh/guides/deployment/ and `/reference/configuration/`.

## Start everything

```sh
export NATS_URL=nats://127.0.0.1:4222 TICK_HZ=10   # same in every process
export STORE_URL=postgres://user:password@127.0.0.1/my_world   # optional: saves the saved kinds
my-game orchestrator --groups 2 --spatial 2          # one active, optional standbys with Postgres
my-game group                                        # any number; each runs many groups
my-game spatial                                      # any number; run spares to scale into
my-game gateway --listen 0.0.0.0:8080 --nats-monitor 127.0.0.1:8222   # add --allow-debug in development only
```

Players connect to `ws://host:8080/ws`; `GET /health` answers `ok`. `examples/medieval/docker-compose.yml` and its `Dockerfile` are a complete template (one image, role per service, `deploy.replicas` for groups and cells).

## Options

| Role | Options (env) |
| --- | --- |
| all (before the role) | `--nats-url` (`NATS_URL`), `--tick-hz` (`TICK_HZ`, default 10), `--store` (`STORE_URL`, Postgres URL; only groups and the orchestrator use it), `--save-every-ms` (`SAVE_EVERY_MS`, default 10000) |
| orchestrator | `--groups` (`GROUPS`), `--spatial` (`SPATIAL`) |
| group | `--group-id` (`GROUP_ID`, default random) |
| spatial | `--spatial-id` (`SPATIAL_ID`, default random) |
| gateway | `--listen` (`LISTEN`), `--nats-monitor` (`NATS_MONITOR`), `--allow-debug` (`ALLOW_DEBUG`) |

Logging: `RUST_LOG` (default `info`; `worldmesh=debug` for per-tick detail).

Each role logs a loopback observability address at startup. Set `OBSERVABILITY_LISTEN` for a fixed private scrape address. Use `/health` for liveness, `/ready` for readiness, and `/metrics` for Prometheus. A draining process stays live and reports unready while it finishes its work. Docs: `/guides/deployment/#probes-and-metrics`.

## Secure the bus

Use `examples/nats/secure.conf` for a private TLS listener with permissions for orchestrator, group, spatial, and gateway. Give each role its matching `NATS_USER` and `NATS_PASSWORD`, or a `.creds` file through `NATS_CREDENTIALS_FILE`. Set `NATS_REQUIRE_TLS=true` and give each process `NATS_CA_FILE` when the server has a private CA. With TLS, list every failover endpoint in `NATS_URL`. For clusters, configure TLS on the cluster routes too. Docs: `/guides/deployment/#secure-the-bus`.

## Scaling

NATS: one server, or a cluster of any size for more traffic and connections. Give every process the cluster's addresses, comma-separated, in `NATS_URL` (`nats://n1:4222,nats://n2:4222`): each connects to one at random and moves to another if it stops. Messages only travel to servers with a subscriber.

Gateways: run as many as you need behind a load balancer (no configuration; each picks its own id, player ids come from the orchestrator). A stopped gateway's players are removed after 3 s and can reconnect to any other.

Named connections can resume through any healthy gateway during the grace period. After normal expiry, a saved player receives a final checkpoint from the owning group before the next connection claims the character. The game can observe these transitions with `world.on_lifecycle`.

Gateway limits apply to each WebSocket after it opens. Configure `MAX_WS_MESSAGE_BYTES`, `MAX_INPUTS_PER_TICK`, `MAX_COMMANDS_PER_SECOND`, and `MAX_WS_MESSAGES_PER_SECOND` for games that need limits beyond the defaults of 65,536 bytes, 32 inputs per tick, 60 commands per second, and 1,024 total messages per second.

Groups and cells: manual for now, from the debug panel (Groups +/-, Spatial Layer Cells +/-, or type a number), which sends `{"t":"debug","set_groups":N}` / `set_spatial` to a gateway started with `--allow-debug`. More groups re-split entities (handed off live); more cells re-split the map (nothing handed off; capped by running cell processes). Watch each group's and cell's `load_pct` (share of each tick spent working) in the metrics (M): add groups or cells past about 50%.

Run standby orchestrators on the same NATS bus and `STORE_URL`. The Postgres leadership lock keeps one active. For a rolling restart, start replacement capacity and send `SIGTERM` one process at a time. Group hosts hand off entities and finish outstanding work. Spatial Layer Cells finish forwarding after reassignment. Gateways stop accepting new sockets and wait for existing sockets and reconnect grace periods to finish.

Roll between builds with the same bus protocol version and compatible game registrations. When the bus version changes or you upgrade from an unversioned build, drain and stop the old roles, apply the policy for the new subject namespace, and start all roles on that version. Startup logs identify the peer and local versions if they differ. Docs: `/reference/protocol/#versioning-the-nats-bus`.

## Saving

With `STORE_URL`, groups write the saved kinds to Postgres (each entity checked every `SAVE_EVERY_MS`, written if it changed; new ones and removals at once) and the orchestrator brings them back about 4 s after the world starts. One database per world; the table `worldmesh_entities` is created on first connect. A crash loses up to one save period of changes. Players' entities are saved if their kind is, but they aren't placed when the world starts: named characters wait for their account to connect. To start fresh, `TRUNCATE worldmesh_entities` before starting (medieval: `docker compose -f examples/medieval/docker-compose.yml down -v`). Docs: `/concepts/saving/`.

## Troubleshooting

| Symptom | Likely cause |
| --- | --- |
| Nobody appears; gateway logs nothing after connect | Orchestrator not running, or no group process registered yet (it waits ~3 s at start) |
| Gateway warns "no player ids from the orchestrator" and turns players away | Orchestrator not running or not reachable on NATS. It also waits 2.5 s after starting before giving out ids |
| A player vanishes and comes back after ~3 s | Their group died or stalled; the gateway re-joined them. Check that group's log and load |
| Others stutter, own entity fine | Snapshots arriving late: gateway or cell overloaded, or network. Check cell load and gateway CPU |
| Own entity corrects (snaps back) often | Inputs arriving late (see the panel's "last input arrived ... late"), or client movement code not bit-identical to the server |
| Bus traffic very high | Big spatial query results: ask only for the components you read (`Query::with::<T>()`), fewer entities (`.nearest(n)`), less often, and make fewer components visible (see the metrics' "Bus traffic by kind") |
| Actions applied late (+2 ticks or more) | A group is lagging (load near 100%, or fake lag left on: check the group legend), or sure deliveries are being sent again (the "Sure deliveries" chart; fake loss left on?) |
| Some `send` actions or inputs never land | The bus is dropping messages: a process can't keep up (load near 100%), or fake loss is on. Use `send_reliable` for what must land |
| Debug panel controls do nothing | Gateway not started with `--allow-debug` |
| Group or orchestrator logs "can't reach the store yet" and doesn't start | Postgres not up, or wrong host, user, password or database in `STORE_URL` |
| "saving failed: retrying" | Postgres went away or refuses writes. The world keeps running and writes wait; anything unwritten is lost if that group process stops |
| "--store is set, but no kind is saved" | The game never calls `world.saved(kind)` |
| Saved entities don't come back after a restart | The orchestrator had no `STORE_URL`, the kind isn't saved, it was a player, or it changed less than one save period before the crash. Look for "bringing back saved entities" in the orchestrator's log |
| "a saved entity couldn't be brought back" | Its kind no longer exists in the game |

## Checklist for production

- [ ] No `--allow-debug` on public gateways.
- [ ] Same `TICK_HZ` and game build everywhere; host clocks synced (NTP).
- [ ] Spare cell processes running; groups scale within existing group processes.
- [ ] NATS monitoring on, gateway `--nats-monitor` set, metrics watched.
- [ ] `STORE_URL` on groups and the orchestrator if the game saves, passed as a secret; Postgres backed up.
- [ ] Remember: auth is the world's `connect` function (none means anyone joins), named players keep their live entity for `LEAVE_AFTER_MS` and can resume through any gateway. Postgres restores saved characters by account after the grace period or a restart.
