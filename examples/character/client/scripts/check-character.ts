import assert from 'node:assert/strict';
import { createInterface } from 'node:readline';
import type { Timed } from '@worldmesh/client';
import { configureController, simulateTick } from '../src/movement.ts';
import type { Axes, Input, Solid, State, Tuning } from '../src/movement.ts';

type Fixture = { yard: Solid[]; tuning: Tuning; limits: Axes; substeps: number };
type Vector = {
  scenario: string;
  state: State;
  changes: Timed<Input>[];
  until: number;
  tickMs: number;
  expectedBits: number[];
  expectedSpeedBits: number;
  expectedGrounded: boolean;
  expectedInput: Input;
};

const buffer = new DataView(new ArrayBuffer(4));
const bits = (value: number) => {
  buffer.setFloat32(0, value);
  return buffer.getUint32(0);
};
let fixture: Fixture | undefined;
let count = 0;
for await (const line of createInterface({ input: process.stdin, crlfDelay: Infinity })) {
  if (!fixture) {
    fixture = JSON.parse(line) as Fixture;
    continue;
  }
  const v = JSON.parse(line) as Vector;
  const controller = configureController(fixture.yard, fixture.limits, fixture.tuning, v.tickMs, fixture.substeps);
  v.state.position = v.state.position.map(Math.fround) as Axes;
  v.state.motion.vertical_speed = Math.fround(v.state.motion.vertical_speed);
  const s = simulateTick(v.state, v.changes, v.until, controller);
  const label = `${v.scenario}, ${v.tickMs} ms tick, case ${count}`;
  assert.deepEqual(s.position.map(bits), v.expectedBits, label);
  assert.equal(bits(s.motion.vertical_speed), v.expectedSpeedBits, label);
  assert.equal(s.motion.grounded, v.expectedGrounded, label);
  assert.deepEqual(s.input, v.expectedInput, label);
  count++;
}
assert.equal(count, 1800, 'Cargo emitted the complete vector suite');
console.log(`${count} character movement cases match Rust bit for bit.`);
