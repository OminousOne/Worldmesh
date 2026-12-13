//! Movement cases for checking the browser controller against the server.
use serde_json::json;
use worldmesh::Timed;
use worldmesh_character::{
    simulate_tick, substep_seconds, yard, Input, Motion, State, TUNING, WORLD,
};

fn main() {
    let solids = yard();
    println!(
        "{}",
        json!({
            "yard": &solids,
            "tuning": TUNING,
            "limits": [WORLD.width, WORLD.height, WORLD.depth],
            "substeps": WORLD.input_substeps,
        }),
    );
    let forward = Input {
        y: -100,
        ..Input::default()
    };
    let right = Input {
        x: 100,
        ..Input::default()
    };
    for tick_ms in [16, 33, 50, 100] {
        for (scenario, position, input) in [
            ("stairs", [7.5, 16.0, 0.0], forward),
            ("barrier", [12.0, 15.0, 0.0], forward),
            ("deck gap", [14.7, 4.0, 16.0 * 0.27], right),
            ("ceiling", [12.0, 4.0, 2.0], Input::default()),
            (
                "corner",
                [23.0, 1.0, 0.0],
                Input {
                    x: 100,
                    y: -100,
                    jump: false,
                },
            ),
        ] {
            let mut state = State {
                position,
                motion: Motion::default(),
                input,
            };
            for tick in 0..90 {
                let mut changes = Vec::new();
                if tick == 0 && matches!(scenario, "deck gap" | "ceiling")
                    || tick == 14 && scenario == "barrier"
                {
                    changes.push(Timed {
                        sub: 4,
                        input: Input {
                            jump: true,
                            ..input
                        },
                    });
                }
                if tick == 20 {
                    changes.push(Timed { sub: 10, input });
                }
                let until = if tick % 7 == 0 { 12.125 } else { 16.0 };
                let next = simulate_tick(
                    state,
                    &changes,
                    until,
                    substep_seconds(tick_ms, WORLD.input_substeps),
                    &solids,
                );
                println!(
                    "{}",
                    json!({
                        "scenario": scenario,
                        "tickMs": tick_ms,
                        "state": state,
                        "until": until,
                        "changes": changes.iter().map(|c| json!({"sub": c.sub, "input": c.input})).collect::<Vec<_>>(),
                        "expectedBits": next.position.map(f32::to_bits),
                        "expectedSpeedBits": next.motion.vertical_speed.to_bits(),
                        "expectedGrounded": next.motion.grounded,
                        "expectedInput": next.input,
                    }),
                );
                state = next;
            }
        }
    }
}
