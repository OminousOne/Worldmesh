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
| `Player` | What `join` gets: `id` (the entity id they are about to have) and `account`. |

- **Returning `Err(reason)`** closes the connection with `{"t": "rejected", "reason": ...}`. The client passes the reason to its `rejected` handler and stops trying to reconnect.
- **It runs on the gateway's thread**, so keep it quick: check a signed token rather than asking a database.
- **Browsers can't put headers on a WebSocket**, so a browser sends its token in the URL: `@worldmesh/client`'s `token` option becomes `?token=`. The `Authorization` header is there for clients that can set one.
- **Everything in `Connect` comes from the client.** Behind a proxy, `from` is the proxy's address, so read the header it sets instead.
- **Worldmesh keeps nothing.** The account reaches `join` and goes no further: if your game wants it on the entity, put it there (`Spawn::new(...).with(Owner(account))`). Tying a connection to a character that outlives it is [accounts and reconnect sessions](https://github.com/OminousOne/Worldmesh/issues/5).
- **Nothing limits how often one client may try.** That's [per-player limits at the gateway](https://github.com/OminousOne/Worldmesh/issues/11).

### Sessions

An account is more than a name for a connection: it gives the player a session, so a dropped connection doesn't cost them their character.

- **Their entity stays** when the socket closes, where they left it, in the same group, for `--leave-after-ms` (30 s by default).
- **Coming back takes it over**: the same entity id, no second `join`, and their view picks up where it was. The client reconnects on its own, so a player who loses their network for a few seconds carries on.
- **A second connection as the same account takes the character over** and the older connection is closed. One account plays one entity.
- **If nobody comes back**, the entity leaves when the grace period runs out, exactly as a disconnect used to work. Its row stays in the store if its kind is [saved](/Worldmesh/concepts/saving/#players).
- **Players without an account** (a world with no `connect` function) have no session and leave as soon as their socket closes, whatever `--leave-after-ms` says.

Two limits worth knowing:

- **A session lives on the gateway that holds it**, so coming back has to reach that gateway: route a player's reconnects to the same one (how most load balancers treat WebSockets). A player who lands on another gateway gets a new entity, and the old gateway drops their session and its entity at once, so no body is left standing. Resuming across gateways is [issue #38](https://github.com/OminousOne/Worldmesh/issues/38).
- **The last input stays in force.** Nothing tells your game that a player went away, so an entity that was walking keeps walking. Hooks for that are [issue #20](https://github.com/OminousOne/Worldmesh/issues/20).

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

`Me` is the entity being simulated, and everything game code can do from it. It dereferences to `Entity`, so `me.id`, `me.x`, `me.y`, `me.player`, `me.get::<T>()`, `me.get_mut::<T>()` and `me.has::<T>()` work directly, and `me.x = ...` moves it.

### Time and identity

| Method | Returns |
| --- | --- |
| `tick()` | The tick being simulated |
| `group()` | The Server Entity Group simulating this entity right now |
| `kind()` | This entity's kind |
| `config()` | The world's config |
| `trace()` | The trace of the command or action being handled, or 0 in a system |
| `position_at(tick)` | Where this entity stood at the end of `tick`. Its current position if `tick` is older than its 20-tick trail. |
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
| `emit_at(x, y, event)` | Shows an event to players who can see (x, y) |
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

All of these give `Nearby`s, which read only visible components:

```rust
pub struct Nearby<'a> {
    pub id: EntityId,
    pub x: f32,
    pub y: f32,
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
    pub player: bool,
    // kind, components
}

pub struct Spawn {
    pub kind: String,
    pub x: f32,
    pub y: f32,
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
    /// Everyone within r of (x, y), except the sender.
    Area { x: f32, y: f32, r: f32 },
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
}

pub struct Facts {
    pub id: EntityId,
    pub group: GroupId,
    pub x: f32,
    pub y: f32,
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
