//! Emits positions the browser should predict, including mid-tick changes and edge clamps.
use serde_json::json;
use worldmesh::Timed;
use worldmesh_flight::{simulate_tick, step_distance, FlightState, Thrust, TUNING, WORLD};

fn main() {
    let directions = [Thrust([1, -1, 1]), Thrust([-1, 0, -1]), Thrust([0, 1, 0])];
    for tick_ms in [16, 33, 50, 100] {
        let mut state = FlightState {
            position: [31.0, 1.0, 63.0],
            thrust: directions[0],
        };
        for tick in 0..120 {
            let changes = [
                Timed {
                    sub: 3,
                    input: directions[tick % directions.len()],
                },
                Timed {
                    sub: 11,
                    input: directions[(tick + 1) % directions.len()],
                },
            ];
            let sub = if tick % 2 == 0 {
                8.375
            } else {
                f32::from(WORLD.input_substeps)
            };
            let next = simulate_tick(
                state,
                &changes,
                sub,
                step_distance(tick_ms, WORLD.input_substeps),
            );
            println!(
                "{}",
                json!({
                    "state": state,
                    "changes": changes.iter().map(|c| json!({"sub": c.sub, "input": c.input})).collect::<Vec<_>>(),
                    "until": sub,
                    "tickMs": tick_ms,
                    "substeps": WORLD.input_substeps,
                    "limits": [WORLD.width, WORLD.height, WORLD.depth],
                    "tuning": TUNING,
                    "expectedBits": next.position.map(f32::to_bits),
                    "expectedThrust": next.thrust,
                }),
            );
            state = next;
        }
    }
}
