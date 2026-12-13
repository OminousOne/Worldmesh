import assert from 'node:assert/strict';
import { createInterface } from 'node:readline';
import type { Timed } from '@worldmesh/client';
import { simulateTick, stepDistance } from '../src/movement.ts';
import type { Axes, FlightState, FlightTuning, Thrust } from '../src/movement.ts';

type Vector = {
  state: FlightState;
  changes: Timed<Thrust>[];
  until: number;
  tickMs: number;
  substeps: number;
  limits: Axes;
  tuning: FlightTuning;
  expectedBits: number[];
  expectedThrust: Thrust;
};

const buffer = new DataView(new ArrayBuffer(4));
const bits = (value: number) => {
  buffer.setFloat32(0, value);
  return buffer.getUint32(0);
};
let count = 0;
for await (const line of createInterface({ input: process.stdin, crlfDelay: Infinity })) {
  const v = JSON.parse(line) as Vector;
  const distance = stepDistance(v.tuning.speed, v.tickMs, v.substeps);
  const state = { position: v.state.position.map(Math.fround) as Axes, thrust: v.state.thrust };
  const output = simulateTick(state, v.changes, v.until, distance, v.limits, Math.fround(v.tuning.inset));
  assert.deepEqual(output.position.map(bits), v.expectedBits, `position in vector ${count}`);
  assert.deepEqual(output.thrust, v.expectedThrust, `held input in vector ${count}`);
  count++;
}
assert.ok(count > 0, 'Cargo emitted flight vectors');
console.log(`${count} 3D movement cases match the Rust server bit for bit.`);
