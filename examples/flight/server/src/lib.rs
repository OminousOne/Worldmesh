use serde::{Deserialize, Serialize};
use worldmesh::{Bundle, Component, Me, Spawn, Stage, Timed, ViewShape, World, WorldConfig};

pub const WORLD: WorldConfig = WorldConfig {
    width: 32,
    height: 32,
    depth: 64,
    chunk_size: 32,
    input_substeps: 16,
    view: ViewShape::Box {
        half_w: 17.0,
        half_h: 17.0,
        half_d: 6.0,
    },
};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct FlightTuning {
    pub speed: f32,
    pub inset: f32,
}

pub const TUNING: FlightTuning = FlightTuning {
    speed: 8.0,
    inset: 0.75,
};

/// One signed direction for each world axis. The most recent input stays held.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Thrust(pub [i8; 3]);

#[derive(Component, Debug, Clone, Default, Serialize, Deserialize)]
struct HeldThrust(Thrust);

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct FlightState {
    pub position: [f32; 3],
    pub thrust: Thrust,
}

pub fn step_distance(tick_ms: u64, substeps: u8) -> f32 {
    TUNING.speed * (tick_ms as f32 / 1000.0) / f32::from(substeps)
}

/// Advance in segments so every input takes effect at the same sub-step on both ends.
pub fn simulate_tick(
    mut state: FlightState,
    changes: &[Timed<Thrust>],
    until_sub: f32,
    distance_per_substep: f32,
) -> FlightState {
    let limits = [WORLD.width, WORLD.height, WORLD.depth];
    let advance = |state: &mut FlightState, substeps: f32| {
        let distance = substeps * distance_per_substep;
        for ((position, thrust), limit) in state.position.iter_mut().zip(state.thrust.0).zip(limits)
        {
            let thrust = f32::from(thrust.clamp(-1, 1));
            *position =
                (*position + thrust * distance).clamp(TUNING.inset, limit as f32 - TUNING.inset);
        }
    };
    let mut from = 0.0;
    for change in changes {
        let at = f32::from(change.sub);
        if at > until_sub {
            break;
        }
        advance(&mut state, at - from);
        state.thrust = change.input;
        from = at;
    }
    advance(&mut state, until_sub - from);
    state
}

fn fly(me: &mut Me<'_>) {
    let state = FlightState {
        position: me.position(),
        thrust: me.get::<HeldThrust>().expect("a drone has thrust").0,
    };
    let substeps = me.config().input_substeps;
    let next = simulate_tick(
        state,
        &me.inputs::<Thrust>(),
        f32::from(substeps),
        step_distance(worldmesh::time::tick_ms(), substeps),
    );
    [me.x, me.y, me.z] = next.position;
    me.get_mut::<HeldThrust>().expect("a drone has thrust").0 = next.thrust;
}

pub fn world() -> World {
    let mut world = World::new(WORLD);
    world
        .input::<Thrust>()
        .kind("drone", Bundle::new().with(HeldThrust::default()))
        .join(|p| Spawn::new_3d("drone", 13.0 + (p.id % 4) as f32 * 2.0, 24.0, 29.0))
        .system_for::<HeldThrust>(Stage::Update, fly)
        .welcome("flight", TUNING);
    world
}

#[cfg(test)]
mod tests {
    use super::*;
    use worldmesh::testing::TestWorld;

    #[test]
    fn a_drone_changes_cells_as_it_climbs_then_leaves_the_other_drones_view() {
        let mut world = TestWorld::new(world(), 2, 2);
        let pilot = world.join_in(1, 1);
        let wingman = world.join_in(2, 2);
        world.step();
        let original_cell = world
            .view(pilot)
            .iter()
            .find(|e| e.id == pilot)
            .unwrap()
            .spatial;
        assert!(world.view(wingman).iter().any(|e| e.id == pilot));

        world.input(pilot, 8, Thrust([0, 0, 1]));
        world.step();
        let step = step_distance(worldmesh::time::tick_ms(), WORLD.input_substeps);
        assert_eq!(world.entity(pilot).unwrap().z, 29.0 + 8.0 * step);

        assert!(world.run_until(120, |w| w.entity(pilot).unwrap().z > 37.0));
        let own = world
            .view(pilot)
            .into_iter()
            .find(|e| e.id == pilot)
            .unwrap();
        assert_ne!(own.spatial, original_cell);
        assert!(!world.view(wingman).iter().any(|e| e.id == pilot));

        world.input(pilot, 0, Thrust([0, 0, -1]));
        assert!(world.run_until(120, |w| w.view(wingman).iter().any(|e| e.id == pilot)));
        world.input(pilot, 0, Thrust::default());
        world.step();
        let stopped = world.entity(pilot).unwrap().position();
        world.run(4);
        assert_eq!(world.entity(pilot).unwrap().position(), stopped);
    }
}
