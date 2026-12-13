import type { Timed } from '@worldmesh/client';

export type Axes = [number, number, number];
export type Thrust = Axes;
export type FlightState = { position: Axes; thrust: Thrust };
export type FlightTuning = { speed: number; inset: number };

export const idle: Thrust = [0, 0, 0];
const f = Math.fround;

export function stepDistance(speed: number, tickMs: number, substeps: number) {
  return f(f(f(speed) * f(tickMs / 1000)) / substeps);
}

// Same sub-step integration and f32 rounding as the Rust example.
export function simulateTick(
  state: FlightState,
  changes: Timed<Thrust>[],
  untilSub: number,
  distancePerSubstep: number,
  limits: Axes,
  inset: number,
): FlightState {
  const position: Axes = [...state.position];
  let thrust = state.thrust;
  let from = 0;
  const advance = (to: number) => {
    const distance = f(f(to - from) * distancePerSubstep);
    for (let axis = 0; axis < 3; axis++) {
      const direction = Math.max(-1, Math.min(1, thrust[axis]));
      const next = f(position[axis] + f(direction * distance));
      position[axis] = Math.max(inset, Math.min(f(limits[axis] - inset), next));
    }
    from = to;
  };
  const end = f(untilSub);
  for (const change of changes) {
    if (change.sub > end) break;
    advance(change.sub);
    thrust = change.input;
  }
  advance(end);
  return { position, thrust };
}
