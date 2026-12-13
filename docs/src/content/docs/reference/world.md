---
title: World, plugins and Me
description: Everything a game registers, and everything its code can do from an entity.
---

## `World`

A game is a `World`. Build it, then hand it to `worldmesh::run`, which checks it, freezes it and runs whichever role the command line asks for.

```rust
let mut world = World::new(WorldConfig {
    width: 64,
    height: 64,
    depth: 0,
    chunk_size: 8,
    view,
    input_substeps: 16,
});
world.plugin(Movement).plugin(Combat);
world.connect(|c| check_token(c.token.as_deref()));   // optional
world.join(|player| Spawn::new("hero", 30.5, 32.5));
worldmesh::run(world).await
```

| Method | Registers |
| --- | --- |
| `plugin(p)` | Calls `p.build(&mut world)`. Any `Fn(&mut World)` is a plugin too. |
| `component::<T>()` | A component only the entity's own server sees |
| `visible::<T>()` | A component players and other entities can see too. Registering it as hidden first is fine. |
| `input::<I>()` | The world's input type. One per world. |
| `command(f)` | A handler for a command `C`: `Fn(&mut Me, &C)` |
| `action(f)` | A handler for an action `A`: `Fn(&mut Me, &A, &Incoming)` |
| `transaction(f)` | One handler for a proposal type `M`. It runs on each participant and returns whether that participant accepts. |
| `transaction_result(f)` | After registering a proposal type, handle its `TransactionOutcome` on the proposing entity. The handler receives `Me`, the original proposal, the outcome, and the participant context. |
| `event::<E>()` | An event type |
| `system(stage, f)` | `Fn(&mut Me)`, for every entity, every tick |
| `system_for::<T>(stage, f)` | The same, only for entities with a `T` |
| `on_lifecycle(f)` | Entity and player lifecycle changes, handled on the owning Server Entity Group by `Fn(&mut Me, Lifecycle)` |
| `kind(name, bundle)` | A kind of entity and its starting components. Calling it again with the same name adds to it. |
| `saved(name)` | Saves entities of this kind when the world runs with a store, so they come back after a restart. Players' entities too, though they wait to be claimed instead of being placed. See [Saving and loading](/Worldmesh/concepts/saving/). |
| `connect(f)` | Who may connect, and who they are: `Fn(&Connect) -> Result<Account, String>`. Optional; without it everyone is let in. |
| `join(f)` | Where and as what a player appears: `Fn(&Player) -> Spawn`. Required. |
| `welcome(key, value)` | Something every player gets when they connect, under `key` |

Building the world panics if two components or two messages share a name, if a message is registered as more than one of command, action and event, or if there's no `join`. Components a kind uses are registered (hidden) if they aren't yet.

## Connections

`connect` is the only thing between the open internet and your world. The gateway runs it for every WebSocket it is offered, before the connection costs a player id:

```rust
world.connect(|c| match c.token.as_deref() {
    Some(token) => account_for(token).ok_or_else(|| "unknown token".to_string()),
    None => Err("no token".to_string()),
});
world.join(|player| match player.account.as_str() {
    "ada" => Spawn::new("hero", 30.5, 32.5).with(Crown),
    _ => Spawn::new("hero", 30.5, 32.5),
});
```

| Type | What it is |
| --- | --- |
| `Connect` | The request, as the gateway received it: `token` (from `?token=` or an `Authorization: Bearer` header), `query`, `headers` (lowercase names), `from` (the address it came from). `param(name)` and `header(name)` read them. |
| `Account` | Your own name for whoever connected: an account id, a player name, anything. `Account::new("ada")`, `as_str()`. |
| `Player` | What `join` gets: `id` (the entity id they are about to have) and `account`. A live session or saved character bypasses `join`. |

- **Returning `Err(reason)`** closes the connection with `{"t": "rejected", "reason": ...}`. The client passes the reason to its `rejected` handler and stops trying to reconnect.
- **It runs on the gateway's thread**, so keep it quick: check a signed token rather than asking a database.
- **Browsers can't put headers on a WebSocket**, so a browser sends its token in the URL: `@worldmesh/client`'s `token` option becomes `?token=`. The `Authorization` header is there for clients that can set one.
- **Everything in `Connect` comes from the client.** Behind a proxy, `from` is the proxy's address, so read the header it sets instead.
- **Return a stable account ID** for the authenticated player. Worldmesh uses it for sessions and saved characters. A game that needs to inspect it during simulation can copy it into a component when `join` runs.
- **Each open socket has [size and rate limits](/Worldmesh/reference/configuration/#gateway).** Connection attempts go through the world's `connect` hook.

### Sessions

An account is more than a name for a connection: it gives the player a session, so a dropped connection doesn't cost them their character.

- **Their entity stays** when the socket closes, where they left it, in the same group, for `--leave-after-ms` (30 s by default).
- **Coming back through any gateway takes over the same entity.** The old gateway stops reporting and commanding it before the new gateway starts. The entity keeps its ID and continues in whichever group owns it, including across a live handoff.
- **A second connection as the same account takes the character over** and the older connection is closed. One account plays one entity.
- **If nobody comes back**, the entity leaves when the grace period expires. If its kind is [saved](/Worldmesh/concepts/saving/#players), the next connection restores the last checkpoint under a new entity ID.
- **Players without an account** (a world with no `connect` function) have no session and leave as soon as their socket closes, whatever `--leave-after-ms` says.

The game controls what happens to held movement and other state when a socket closes. Use the `Disconnect` hook to clear the input state your systems keep in components. Inputs queued by that connection stop applying once the hook runs.

## Lifecycle hooks

Register `world.on_lifecycle` from a plugin. Every handler receives the affected entity as `&mut Me` and runs in registration order on the Server Entity Group that owns it. Handlers can change components, send actions, and emit events.

| `Lifecycle` | When it runs |
| --- | --- |
| `Spawn` | A new entity is placed, before its first systems tick. A freshly created player gets `Spawn` before `Join`. |
| `Join` | A player entity is created or a named player claims a saved character. The gateway's `World::join` spawn function only runs for a fresh character. |
| `Disconnect` | A named player's socket closes and the entity stays through the grace period. |
| `Resume` | A connection takes over a live named player entity, including when it replaces a socket that's still open. |
| `Handoff { from }` | An entity arrives at the receiving group during a live handoff. `from` is the previous group and `me.group()` is the receiving group. |
| `Leave` | A player leaves the simulation. For a named session this happens after grace expires, and for an anonymous connection it happens on disconnect. |
| `Despawn` | The entity is being removed by `me.despawn()` or leaving the world. A session's `Leave` runs first. |

```rust
use worldmesh::Lifecycle;

world.on_lifecycle(|me, event| {
    if event == Lifecycle::Disconnect {
        if let Some(movement) = me.get_mut::<Movement>() {
            movement.direction = (0.0, 0.0);
        }
    }
});
```

Loading an existing entity from a restart or a group recovery skips the spawn and handoff hooks. Claiming a saved player in a new session still triggers `Join`. Live handoffs carry the session's delivery history, so retrying the same notification does not run its hook twice. Work the group loses in a crash follows the same checkpoint rules as other simulation changes.

## `Plugin`

```rust
pub trait Plugin {
    fn build(&self, world: &mut World);
}
```

A plugin holds whatever its handlers share, like the map: wrap it in an `Arc` and clone it into each closure. Handlers and systems must be `Send + Sync + 'static`. They run on many threads and many servers, so keep per-entity state in components, never in the plugin.

## Components and messages

```rust
pub trait Component: Wire {
    const NAME: &'static str;
}
pub trait Message: Wire {
    const NAME: &'static str;
}
```

`Wire` is `Serialize + DeserializeOwned + Clone + Send + Sync + 'static`. Derive both:

```rust
// Named "health".
#[derive(Component, Clone, Serialize, Deserialize)]
struct Health(u16);

// Named "use" instead of "use_ability".
#[derive(Message, Clone, Serialize, Deserialize)]
#[worldmesh(name = "use")]
struct UseAbility {
    ability: Ability,
}
```

## `Stage`

| Stage | Runs |
| --- | --- |
| `Stage::First` | First, across every entity |
| `Stage::Update` | Next |
| `Stage::Last` | Last |

Within a stage, systems run in the order they were registered. Commands and actions that arrived are handled before `First`.

## `Me`

`Me` is the entity being simulated, and everything game code can do from it. It dereferences to `Entity`, so `me.id`, `me.x`, `me.y`, `me.z`, `me.player`, `me.get::<T>()`, `me.get_mut::<T>()` and `me.has::<T>()` work directly, and `me.x = ...` moves it.

### Time and identity

| Method | Returns |
| --- | --- |
| `tick()` | The tick being simulated |
| `group()` | The Server Entity Group simulating this entity right now |
| `kind()` | This entity's kind |
| `config()` | The world's config |
| `trace()` | The trace of the command or action being handled, or 0 in a system |
| `position_at(tick)` | Where this entity stood at the end of `tick`. Its current position if `tick` is older than its 20-tick trail. |
| `position()`, `position_at_3d(tick)` | Current and historical positions as `[x, y, z]` |
| `inputs::<I>()` | Its player's inputs due this tick, each with its sub-step (`Timed<I>`). Empty outside systems. |

### Changing itself

| Method | Does |
| --- | --- |
| `insert(c)` | Adds a component, or replaces the one of its type |
| `remove::<T>()` | Removes a component and returns it |
| `get_mut::<T>()` | Changes a component in place |
| `despawn()` | Removes this entity after this callback. A player's entity comes back: the gateway joins them again. |

### Affecting others

| Method | Does |
| --- | --- |
| `send(to, action) -> u64` | Sends an action once. It normally lands on the next tick wherever the target is, and the bus can drop it. Returns its trace. |
| `send_reliable(to, action) -> u64` | Sends an action that's sure to land, exactly once: sent again until the target's group confirms it, for up to 5 s. Normally lands on the next tick too. Returns its trace. |
| `transaction(&[ids], proposal)` | Queues an [atomic exchange](/Worldmesh/concepts/entities-and-actions/#transactions) involving this entity and the named entities. Returns a `Result<(), TransactionError>`. |
| `emit(event)` | Shows an event to players who can see this entity, and to its own player |
| `emit_at(x, y, event)` | Shows an event at (x, y) at the entity's z |
| `emit_at_3d(x, y, z, event)` | Shows an event at an explicit position on all three axes |
| `emit_involving(event, &[ids])` | Like `emit`, plus these players wherever they are |
| `spawn(spawn)` | Creates an entity. The orchestrator gives it an id and a group, and it ticks within a tick or two. |

### Knowing about others

| Method | Returns |
| --- | --- |
| `local()` | The other entities in this group: exact and current |
| `query(q)` | A spatial query: which entities are within a radius, in any group. Results by the next tick. `q` is a radius or a `Query`. |
| `sensed()` | Other groups' entities from the latest query results. Dropped after a second. |
| `nearby(r)` | Everything this entity knows of within `r` tiles, from both |
| `find(id)` | What this entity knows of one entity, if anything |

All of these give `Nearby`s, which read only visible components. In a 3D world, queries and `nearby` include z in the distance. Use `Nearby::distance_to_3d(x, y, z)` to measure that distance.

```rust
pub struct Nearby<'a> {
    pub id: EntityId,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub group: GroupId,
    pub player: bool,
    /// Exact and current (this group), or from query results.
    pub local: bool,
    // ...
}

impl Nearby<'_> {
    fn kind(&self) -> &str;
    /// None if T isn't visible, or wasn't asked for.
    fn get<T: Component>(&self) -> Option<T>;
    fn has<T: Component>(&self) -> bool;
    fn distance_to(&self, x: f32, y: f32) -> f32;
}
```

### `Query`

```rust
// Everyone within 6 tiles, with every visible component.
me.query(6.0);
// The 5 nearest plus `foe`, and of each only `Dead`.
me.query(Query::within(12.0).nearest(5).target(foe).with::<Dead>());
```

| Method | Narrows the results to |
| --- | --- |
| `Query::within(r)` | Entities within `r` tiles |
| `.nearest(n)` | The `n` closest. 0 means all. |
| `.target(id)` | Always include `id` if it's in range |
| `.with::<T>()` | Only these visible components. Call it again for more. |

## Types

```rust
pub struct Entity {
    pub id: EntityId,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub player: bool,
    // kind, components
}

pub struct Spawn {
    pub kind: String,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    // extra components
}
impl Spawn {
    fn new(kind: &str, x: f32, y: f32) -> Spawn;
    fn with<T: Component>(self, c: T) -> Spawn;
}

pub struct Bundle { /* components */ }
impl Bundle {
    fn new() -> Bundle;
    fn with<T: Component>(self, c: T) -> Bundle;
}

pub struct Timed<I> {
    pub sub: u8,
    pub input: I,
}

pub enum To {
    Entity(EntityId),
    /// Everyone within r of (x, y) at the sender's z, except the sender.
    Area { x: f32, y: f32, r: f32 },
    /// Everyone within r of (x, y, z), except the sender.
    Area3d { x: f32, y: f32, z: f32, r: f32 },
    /// Everyone except the sender.
    Everyone,
}

pub struct Incoming {
    /// Stamped by the sender's group.
    pub from: Facts,
    /// Set if this was sent to an area this entity stands in.
    pub area: Option<(f32, f32, f32)>,
    pub everyone: bool,
    /// Passed on by this entity's previous group.
    pub forwarded: bool,
    pub trace: u64,
    /* private fields */
}

impl Incoming {
    fn area_3d(&self) -> Option<([f32; 3], f32)>;
}

pub struct Facts {
    pub id: EntityId,
    pub group: GroupId,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub tick: u64,
}
```

`EntityId` and `GroupId` are `u32`. Players' ids run from 1; spawned entities' from `SPAWNED_ID_START` (2³¹).

## Rules of thumb

- **Keep entity state in components.** Plugins are shared and never change. Anything per entity must travel with the entity.
- **Never assume where another entity is simulated.** It might be in this group now and another one next tick. Use actions for independent changes and transactions when several entities must change together.
- **Judge actions by `from` and `position_at(from.from.tick)`**, never by what the sender claims in the action.
- **Seed randomness from the entity and the tick**, so an entity decides the same thing whichever group simulates it.
- **Ask only for what you'll read.** `Query::with` keeps spatial query results small, and they're the biggest thing on the bus in a crowd.
