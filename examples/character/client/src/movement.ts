import type { Timed } from '@worldmesh/client';

export type Axes = [number, number, number];
export type Solid = { min: Axes; max: Axes; surface: 'stair' | 'deck' | 'barrier' };
export type Input = { x: number; y: number; jump: boolean };
export type Motion = { vertical_speed: number; grounded: boolean };
export type State = { position: Axes; motion: Motion; input: Input };
export type Tuning = {
  radius: number;
  height: number;
  step_height: number;
  speed: number;
  gravity: number;
  jump_speed: number;
};
export type Controller = {
  solids: Solid[];
  limits: Axes;
  tuning: Tuning;
  substeps: number;
  secondsPerSubstep: number;
};

export const idle: Input = { x: 0, y: 0, jump: false };
export const grounded: Motion = { vertical_speed: 0, grounded: true };
const f = Math.fround;

export function configureController(solids: Solid[], limits: Axes, tuning: Tuning, tickMs: number, substeps: number): Controller {
  const point = ([x, y, z]: Axes): Axes => [f(x), f(y), f(z)];
  return {
    solids: solids.map(s => ({ ...s, min: point(s.min), max: point(s.max) })),
    limits,
    tuning: {
      radius: f(tuning.radius), height: f(tuning.height), step_height: f(tuning.step_height),
      speed: f(tuning.speed), gravity: f(tuning.gravity), jump_speed: f(tuning.jump_speed),
    },
    substeps,
    secondsPerSubstep: f(f(tickMs / 1000) / substeps),
  };
}

function overlapsFeet(solid: Solid, [x, y]: Axes, radius: number) {
  return f(x + radius) > solid.min[0] && f(x - radius) < solid.max[0]
    && f(y + radius) > solid.min[1] && f(y - radius) < solid.max[1];
}

function blocks(solid: Solid, position: Axes, tuning: Tuning) {
  const z = position[2];
  return overlapsFeet(solid, position, tuning.radius) && z < solid.max[2] && f(z + tuning.height) > solid.min[2];
}

function moveHorizontal(state: State, { solids, limits, tuning }: Controller, dt: number) {
  const x = f(state.input.x / 100);
  const y = f(state.input.y / 100);
  const length = Math.max(1, f(Math.sqrt(f(f(x * x) + f(y * y)))));
  const distance = f(f(dt * tuning.speed) / length);
  for (const [axis, direction] of [x, y].entries()) {
    if (!direction) continue;
    const candidate: Axes = [...state.position];
    candidate[axis] = Math.max(tuning.radius,
      Math.min(f(limits[axis] - tuning.radius), f(candidate[axis] + f(direction * distance))));
    const z = candidate[2];
    let top = z;
    for (const solid of solids) {
      if (blocks(solid, candidate, tuning)) top = Math.max(top, solid.max[2]);
    }
    if (top === z) {
      state.position = candidate;
    } else if (state.motion.grounded && f(top - z) <= tuning.step_height) {
      candidate[2] = top;
      if (!solids.some(solid => blocks(solid, candidate, tuning))) state.position = candidate;
    }
  }
}

function moveVertical(state: State, { solids, limits, tuning }: Controller, dt: number) {
  const z = state.position[2];
  const motion = state.motion;
  motion.vertical_speed = f(motion.vertical_speed - f(tuning.gravity * dt));
  const next = f(z + f(motion.vertical_speed * dt));
  motion.grounded = false;
  if (motion.vertical_speed <= 0) {
    let floor = 0;
    for (const solid of solids) {
      if (solid.max[2] <= z && overlapsFeet(solid, state.position, tuning.radius)) floor = Math.max(floor, solid.max[2]);
    }
    state.position[2] = Math.max(next, floor);
    if (next <= floor) {
      motion.vertical_speed = 0;
      motion.grounded = true;
    }
  } else {
    const head = f(f(z + tuning.height) - f(0.0001));
    let ceiling = limits[2];
    for (const solid of solids) {
      if (solid.min[2] >= head && overlapsFeet(solid, state.position, tuning.radius)) ceiling = Math.min(ceiling, solid.min[2]);
    }
    const belowCeiling = f(ceiling - tuning.height);
    state.position[2] = Math.min(next, belowCeiling);
    if (next >= belowCeiling) motion.vertical_speed = 0;
  }
}

// Mirror the Rust controller exactly, including f32 rounding at collision boundaries.
export function simulateTick(start: State, changes: Timed<Input>[], untilSub: number, controller: Controller): State {
  const state: State = { position: [...start.position], motion: { ...start.motion }, input: start.input };
  let change = 0;
  const end = f(untilSub);
  for (let sub = 0; sub < Math.ceil(end); sub++) {
    for (; changes[change]?.sub === sub; change++) {
      const { input } = changes[change];
      if (input.jump && !state.input.jump && state.motion.grounded) {
        state.motion = { vertical_speed: controller.tuning.jump_speed, grounded: false };
      }
      state.input = input;
    }
    const dt = f(Math.min(f(end - sub), 1) * controller.secondsPerSubstep);
    moveHorizontal(state, controller, dt);
    moveVertical(state, controller, dt);
  }
  return state;
}
