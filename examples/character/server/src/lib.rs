use serde::{Deserialize, Serialize};
use worldmesh::{Bundle, Component, Me, Spawn, Stage, Timed, ViewShape, World, WorldConfig};

pub const WORLD: WorldConfig = WorldConfig {
    width: 24,
    height: 24,
    depth: 16,
    chunk_size: 4,
    input_substeps: 16,
    view: ViewShape::Box {
        half_w: 13.0,
        half_h: 13.0,
        half_d: 5.0,
    },
};

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Surface {
    Stair,
    Deck,
    Barrier,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Solid {
    min: [f32; 3],
    max: [f32; 3],
    surface: Surface,
}

/// The same solid boxes are drawn by the browser and used by both controllers.
pub fn yard() -> Vec<Solid> {
    let mut solids = vec![
        Solid {
            min: [11.0, 13.8, 0.0],
            max: [13.0, 14.4, 0.65],
            surface: Surface::Barrier,
        },
        Solid {
            min: [15.5, 10.0, 0.0],
            max: [17.0, 14.6, 1.4],
            surface: Surface::Barrier,
        },
        Solid {
            min: [18.5, 12.2, 0.0],
            max: [21.5, 15.3, 0.8],
            surface: Surface::Deck,
        },
        Solid {
            min: [20.0, 16.6, 0.0],
            max: [22.5, 19.0, 0.3],
            surface: Surface::Stair,
        },
    ];
    for step in 1..=16 {
        let step = step as f32;
        solids.push(Solid {
            min: [5.5, 15.0 - step * 0.6, 0.0],
            max: [9.5, 15.0 - (step - 1.0) * 0.6, step * 0.27],
            surface: Surface::Stair,
        });
    }
    let end = 15.0 - 16.0 * 0.6;
    let height = 16.0 * 0.27;
    solids.extend([
        Solid {
            min: [5.5, 2.0, height - 0.45],
            max: [15.0, end, height],
            surface: Surface::Deck,
        },
        Solid {
            min: [17.0, 2.0, height - 0.45],
            max: [21.5, end, height],
            surface: Surface::Deck,
        },
    ]);
    solids
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Tuning {
    radius: f32,
    height: f32,
    step_height: f32,
    speed: f32,
    gravity: f32,
    jump_speed: f32,
}

pub const TUNING: Tuning = Tuning {
    radius: 0.32,
    height: 1.65,
    step_height: 0.32,
    speed: 5.2,
    gravity: 18.0,
    jump_speed: 6.4,
};

/// Quantized horizontal input in world axes, and whether jump is held.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Input {
    pub x: i8,
    pub y: i8,
    pub jump: bool,
}

#[derive(Component, Debug, Clone, Default, Serialize, Deserialize)]
struct Held(Input);

/// State needed to continue a jump from an authoritative snapshot.
#[derive(Component, Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Motion {
    pub vertical_speed: f32,
    pub grounded: bool,
}

impl Default for Motion {
    fn default() -> Self {
        Self {
            vertical_speed: 0.0,
            grounded: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct State {
    pub position: [f32; 3],
    pub motion: Motion,
    pub input: Input,
}

impl Solid {
    fn overlaps_feet(&self, [x, y, _]: [f32; 3]) -> bool {
        let r = TUNING.radius;
        x + r > self.min[0] && x - r < self.max[0] && y + r > self.min[1] && y - r < self.max[1]
    }

    fn blocks(&self, position: [f32; 3]) -> bool {
        let z = position[2];
        self.overlaps_feet(position) && z < self.max[2] && z + TUNING.height > self.min[2]
    }
}

fn move_horizontal(state: &mut State, solids: &[Solid], dt: f32) {
    let x = f32::from(state.input.x) / 100.0;
    let y = f32::from(state.input.y) / 100.0;
    let length = (x * x + y * y).sqrt().max(1.0);
    let distance = dt * TUNING.speed / length;
    let limits = [WORLD.width as f32, WORLD.height as f32];
    for (axis, direction) in [x, y].into_iter().enumerate() {
        if direction == 0.0 {
            continue;
        }
        let mut candidate = state.position;
        candidate[axis] = (candidate[axis] + direction * distance)
            .clamp(TUNING.radius, limits[axis] - TUNING.radius);
        let z = candidate[2];
        let top = solids
            .iter()
            .filter(|s| s.blocks(candidate))
            .fold(z, |top, s| top.max(s.max[2]));
        if top == z {
            state.position = candidate;
        } else if state.motion.grounded && top - z <= TUNING.step_height {
            candidate[2] = top;
            if !solids.iter().any(|s| s.blocks(candidate)) {
                state.position = candidate;
            }
        }
    }
}

fn move_vertical(state: &mut State, solids: &[Solid], dt: f32) {
    let z = state.position[2];
    state.motion.vertical_speed -= TUNING.gravity * dt;
    let next = z + state.motion.vertical_speed * dt;
    let under = solids.iter().filter(|s| s.overlaps_feet(state.position));
    state.motion.grounded = false;
    if state.motion.vertical_speed <= 0.0 {
        let floor = under
            .map(|s| s.max[2])
            .filter(|&top| top <= z)
            .fold(0.0_f32, f32::max);
        state.position[2] = next.max(floor);
        if next <= floor {
            state.motion.vertical_speed = 0.0;
            state.motion.grounded = true;
        }
    } else {
        let head = z + TUNING.height;
        let ceiling = under
            .map(|s| s.min[2])
            .filter(|&bottom| bottom >= head - 0.0001)
            .fold(WORLD.depth as f32, f32::min)
            - TUNING.height;
        state.position[2] = next.min(ceiling);
        if next >= ceiling {
            state.motion.vertical_speed = 0.0;
        }
    }
}

pub fn substep_seconds(tick_ms: u64, substeps: u8) -> f32 {
    (tick_ms as f32 / 1000.0) / f32::from(substeps)
}

/// A short fixed sub-step keeps contacts and input edges the same in Rust and TypeScript.
pub fn simulate_tick(
    mut state: State,
    changes: &[Timed<Input>],
    until_sub: f32,
    seconds_per_substep: f32,
    solids: &[Solid],
) -> State {
    let mut changes = changes.iter().peekable();
    for sub in 0..until_sub.ceil() as u8 {
        while let Some(change) = changes.next_if(|change| change.sub == sub) {
            if change.input.jump && !state.input.jump && state.motion.grounded {
                state.motion = Motion {
                    vertical_speed: TUNING.jump_speed,
                    grounded: false,
                };
            }
            state.input = change.input;
        }
        let dt = (until_sub - f32::from(sub)).min(1.0) * seconds_per_substep;
        move_horizontal(&mut state, solids, dt);
        move_vertical(&mut state, solids, dt);
    }
    state
}

pub fn world() -> World {
    let solids = yard();
    let mut world = World::new(WORLD);
    world
        .visible::<Motion>()
        .input::<Input>()
        .kind(
            "runner",
            Bundle::new().with(Held::default()).with(Motion::default()),
        )
        .join(|p| {
            let x = [12.0, 13.5, 10.5, 15.0][p.id.saturating_sub(1) as usize % 4];
            Spawn::new_3d("runner", x, 19.0, 0.0)
        })
        .welcome("yard", &solids)
        .welcome("controller", TUNING)
        .system_for::<Held>(Stage::Update, move |me: &mut Me<'_>| {
            let state = State {
                position: me.position(),
                motion: *me.get::<Motion>().expect("a runner has motion"),
                input: me.get::<Held>().expect("a runner has held input").0,
            };
            let substeps = me.config().input_substeps;
            let next = simulate_tick(
                state,
                &me.inputs::<Input>(),
                f32::from(substeps),
                substep_seconds(worldmesh::time::tick_ms(), substeps),
                &solids,
            );
            [me.x, me.y, me.z] = next.position;
            *me.get_mut::<Motion>().expect("a runner has motion") = next.motion;
            me.get_mut::<Held>().expect("a runner has held input").0 = next.input;
        });
    world
}

#[cfg(test)]
mod tests {
    use super::*;
    use worldmesh::testing::TestWorld;

    #[test]
    fn a_character_can_jump_a_barrier_and_land_after_a_handoff() {
        let mut world = TestWorld::new(world(), 2, 2);
        let runner = world.join_in(1, 1);
        let observer = world.join_in(2, 2);
        let walk = Input {
            y: -100,
            ..Input::default()
        };
        world.input(runner, 0, walk);
        world.run(16);
        let blocked = world.entity(runner).unwrap();
        assert!(blocked.y >= 14.4 + TUNING.radius - 0.01);
        assert_eq!(blocked.z, 0.0);

        world.input(runner, 8, Input { jump: true, ..walk });
        world.step();
        assert!(world.entity(runner).unwrap().z > 0.0);
        world.hand_off(runner, 2);
        assert!(world.run_until(20, |w| w.group_of(runner) == Some(2)));
        world.run(12);
        let landed = world.entity(runner).unwrap();
        assert!(landed.y < 13.8);
        assert_eq!(landed.z, 0.0);
        assert!(landed.get::<Motion>().unwrap().grounded);
        assert!(world.view(observer).iter().any(|e| e.id == runner));
    }

    #[test]
    fn walking_climbs_the_stairsteps_and_lands_on_the_deck() {
        let solids = yard();
        let mut state = State {
            position: [7.5, 16.0, 0.0],
            motion: Motion::default(),
            input: Input {
                y: -100,
                ..Input::default()
            },
        };
        for _ in 0..70 {
            state = simulate_tick(state, &[], 16.0, substep_seconds(33, 16), &solids);
        }
        assert_eq!(state.position[2], 16.0 * 0.27);
        assert!(state.motion.grounded);
        assert!(state.position[1] < 5.4);
    }
}
