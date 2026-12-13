# Working on Worldmesh

Instructions for AI coding agents (and people) changing this repository. If you're building a
game *on* Worldmesh rather than changing Worldmesh, use the skills in `skills/` and the docs at
https://ominousone.github.io/Worldmesh/ (machine-readable: `/llms.txt`, `/llms-full.txt`).

## Layout

| Path | What |
| --- | --- |
| `crates/worldmesh` | The library games depend on: re-exports everything below and the derives, plus `worldmesh::run` (`cli`) |
| `crates/worldmesh-core` | Shared by every process: `protocol` (every message), `bus` (NATS, MessagePack or JSON), `codec`, `config`, `subjects`, `time`, `stats`, `views` |
| `crates/worldmesh-sim` | Server Entity Groups: the game model (`world`: World, Plugin, Rules; `component`; `entity`; `me`) and simulation (`group`). `test_game` (feature `test-game`) is the library's own test fixture, not for games |
| `crates/worldmesh-macros` | `#[derive(Component)]` and `#[derive(Message)]` |
| `crates/worldmesh-spatial`, `-orchestrator`, `-gateway` | One crate per role; the gateway also has `snapshot` (compact client snapshots) |
| `crates/worldmesh-store` | Saving: `SavedEntity`, the `Store` trait, `open(url)`, `PostgresStore`, `MemoryStore` (tests), and `Saver` (the background writer groups use) |
| `crates/worldmesh-testing` | `TestWorld` |
| `packages/client` | `@worldmesh/client` (TypeScript): connection, snapshot decoding, interpolation, prediction |
| `packages/debug` | `@worldmesh/debug` (TypeScript): the debug panel, metrics and bus view |
| `examples/hello` | Tag: the smallest complete game (server only) |
| `examples/medieval` | A full game: `server/` (Rust) and `client/` (Pixi), with Docker files |
| `docs` | The documentation site (Astro Starlight); pages in `docs/src/content/docs`, the landing page and the interactive diagrams in `docs/src/components` (diagrams port the library's own logic, so keep them in step), colors and fonts in `docs/src/styles/theme.css` |
| `skills` | Agent skills for building on Worldmesh (linked from `.claude/skills`) |

## Commands

```sh
cargo test --workspace                 # every Rust test (library, examples)
WORLDMESH_TEST_POSTGRES=postgres://... cargo test -p worldmesh-store   # also against a real Postgres
cargo clippy --workspace --all-targets # must be clean
npm install && npm test && npm run typecheck   # TypeScript packages and the example client
npm run parity -w medieval-client      # TS movement vs Rust, bit for bit (needs cargo)
make docs                              # build the docs site
make example                           # the medieval example in Docker
```

Run all of the first three before committing.

## Rules

- **The library is only the networking.** No game features in `crates/`: no health, movement, inventory or anything a game would define. A feature that only some games need belongs in an example plugin (or, later, an optional plugin crate), never in the core. What an entity gets from the library is its id, position, player flag and kind.
- **Game code runs only in Server Entity Groups.** Cells, the orchestrator and gateways handle components and messages as ids and MessagePack bytes (the gateway also runs the world's `connect` and `join` functions, checks players' inputs and commands against their types, and names things for JSON clients). Keep it that way.
- **The connect function is the only check on who joins.** It runs in the gateway (`ws_handler`) before a player id is taken, and the `Account` it returns reaches `join`. Changes to it need tests in `world.rs` (the hook) and the gateway (what `Connect` carries).
- **The orchestrator grants a named session to one gateway at a time.** The player can reconnect through any gateway before `leave_after` expires and keep the same entity. The holding gateway kicks the old socket, finishes reliable deliveries and stops reporting the player before acknowledging a transfer. Only the holding gateway publishes `Leave` on expiry. The gateway's `Sessions` and the orchestrator both check the gateway, connection (`ConnId`) and claim time before acting on a session message. Players without an account leave as soon as the socket closes. Changes here need tests in the gateway's `Sessions` tests.
- **Bus subjects are versioned and NATS enforces permissions by subject.** Use logical names such as `control.groups` with the bus helpers. Bump `bus::PROTOCOL_VERSION` for incompatible subject or message changes and keep the version announcements readable by every build. Update `examples/nats/secure.conf` when the bus version or a role's subjects change, and check the policy with a running NATS server.
- **Lifecycle handlers run on the owning Server Entity Group.** Only the receiving group runs a handoff hook. Session notifications follow reliable entity delivery and carry the connection generation through handoffs. Normal player departure runs `Leave` and then `Despawn` before the final save. Keep the named-session claim fenced while that checkpoint is pending. Test hook ordering and handoffs with `TestWorld`.
- **Actions are delivered on the next tick, wherever the target is, and never applied twice.** `send` sends once; `send_reliable`, players' commands and latest inputs, and handoffs are sent again until confirmed (`worldmesh-core` `reliable.rs`); groups ignore an input older than one already applied. Anything touching delivery (`worldmesh-sim` `group.rs`: `route`, `confirm`, `resend`, `forward`, `deliver_envelopes`, `first_delivery`; the cells' `route_area`; the gateway's commands and inputs; `schedule_input`) needs a test in `group/tests.rs` or `testing.rs`, including mid-handoff and lossy-bus (`TestWorld::lose`) cases.
- **Saved data outlives the code that wrote it.** Components are saved as JSON under their registered names (`world.rs`: `to_saved`, `from_saved`), so a renamed or changed component must still load old rows: unknown components are dropped with a warning, missing ones come from the kind's defaults, an unknown kind is an error. Every write carries its tick and the store keeps the newest (`postgres.rs` `WRITE`, `memory.rs`), which is what makes a late write from an entity's old group harmless; keep that for any new store, and run `tests::behaves` on it. A player's entity is saved if its kind is (`check_saves` makes no exception for players), but `Store::index`, the list a world places when it starts, leaves players' ids out: a saved player is claimed, not placed. `worldmesh-store` mirrors `SPAWNED_ID_START` to know which ids are players'. Changes to when groups write (`group.rs`: `check_saves`, `restore`) or to loading (the orchestrator's `Loading`) need tests in `group/tests.rs` or `testing.rs` (`TestWorld::save_to`, `restart`).
- **The snapshot format is shared with TypeScript.** Changing `crates/worldmesh-gateway/src/snapshot.rs` means changing `packages/client/src/snapshot.ts`, then running `WORLDMESH_WRITE_FIXTURES=1 cargo test -p worldmesh-gateway fixture` and the client's tests.
- **Protocol types mirror TypeScript types** in `packages/client/src/protocol.ts` (Rust side: `crates/worldmesh-core/src/protocol.rs`). Change both.
- **MSRV is 1.87.** Don't use newer std APIs.
- **Docs**: when behaviour or API changes, update the matching page in `docs/src/content/docs`, and the skills if they mention it.

## Style

- Comments and docs: plain, direct sentences that say what something is for. No em dashes anywhere (use colons, commas or parentheses).
- Tests read as sentences: `fn a_hit_on_a_unit_moving_between_groups_lands_exactly_once()`.
- Names for the roles are fixed: Server Entity Group (group), Spatial Layer Cell (cell), orchestrator, gateway.
