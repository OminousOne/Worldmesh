import '@fontsource/barlow-condensed/latin-600.css';
import './style.css';
import { WorldmeshClient } from '@worldmesh/client';
import type { Position, PredictionRules } from '@worldmesh/client';
import { idle, simulateTick, stepDistance } from './movement.ts';
import type { Axes, FlightState, FlightTuning, Thrust } from './movement.ts';
import { createRange, gates } from './scene.ts';

function byId<T extends HTMLElement>(id: string) {
  return document.getElementById(id) as T;
}
function text(element: HTMLElement, value: string) {
  if (element.textContent !== value) element.textContent = value;
}
const axes = (p: Position): Axes => [p.x, p.y, p.z ?? 0];
const status = byId('connection');
const course = byId('course');
const hint = byId('course-hint');
const restart = byId<HTMLButtonElement>('restart');
const altitude = byId<HTMLOutputElement>('altitude');
const meter = byId<HTMLMeterElement>('height');
const cell = byId('cell');
const group = byId('group');
const nearby = byId('nearby');
const corrections = byId('corrections');
const predict = byId<HTMLInputElement>('prediction');
const controls = [...document.querySelectorAll<HTMLButtonElement>('button[data-key]')];

let range: ReturnType<typeof createRange> | undefined;
try {
  range = createRange(byId('scene'));
} catch (error) {
  console.error(error);
  const notice = byId('graphics-error');
  notice.textContent = 'A browser with WebGL 2 is needed to display the flight range.';
  notice.hidden = false;
}

let gate = 0;
function setGate(next: number) {
  gate = next;
  const complete = gate === gates.length;
  text(course, complete ? 'Course complete' : `Gate ${gate + 1} of ${gates.length}`);
  text(hint, complete ? 'Keep flying or start another run.' : 'Fly through the amber ring.');
  restart.hidden = !complete;
}
restart.addEventListener('click', () => setGate(0));

let limits: Axes = [32, 32, 64];
let substeps = 16;
let inset = 0.75;
let perStep = 0;
const prediction: PredictionRules<FlightState, Thrust> = {
  idle,
  isIdle: (thrust) => thrust.every((v) => v === 0),
  fromServer: (position, thrust) => ({ position: axes(position), thrust }),
  simulateTick: (state, changes, until = substeps) => simulateTick(state, changes, until, perStep, limits, inset),
  position: ({ position: [x, y, z] }) => ({ x, y, z }),
};

const gateway = new URL('/ws', window.location.href);
gateway.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
let ready = false;
let lastSent = idle;
const client = new WorldmeshClient<{}, {}, { flight: FlightTuning }, Thrust, {}, FlightState>(
  { url: gateway.toString(), prediction },
  {
    status: (state) => {
      if (state === 'connected') {
        status.dataset.state = 'connecting';
        text(status, 'Joining world');
      } else {
        ready = false;
        lastSent = idle;
        status.dataset.state = state === 'connecting' ? 'connecting' : 'offline';
        text(status, state === 'connecting' ? 'Connecting' : 'Reconnecting');
      }
    },
    welcome: ({ world, game, tick_ms }) => {
      limits = [world.width, world.height, world.depth ?? 64];
      substeps = world.input_substeps;
      inset = Math.fround(game.flight.inset);
      perStep = stepDistance(game.flight.speed, tick_ms, substeps);
      meter.max = limits[2];
      text(byId('boundary'), `Cell boundary at ${world.chunk_size}`);
      setGate(0);
    },
    snapshot: () => {
      if (ready || !client.entities.has(client.me)) return;
      ready = true;
      status.dataset.state = 'online';
      text(status, 'Online');
      syncThrust();
    },
  },
);
predict.addEventListener('change', () => {
  if (client.predictor) client.predictor.enabled = predict.checked;
});

const keyCodes = new Map([
  ['KeyW', 'KeyW'], ['ArrowUp', 'KeyW'], ['KeyA', 'KeyA'], ['ArrowLeft', 'KeyA'],
  ['KeyS', 'KeyS'], ['ArrowDown', 'KeyS'], ['KeyD', 'KeyD'], ['ArrowRight', 'KeyD'],
  ['KeyE', 'KeyE'], ['KeyQ', 'KeyQ'],
]);
const keys = new Set<string>();
const pointers = new Map<number, string>();
function syncThrust() {
  const active = new Set(pointers.values());
  for (const key of keys) active.add(keyCodes.get(key)!);
  for (const button of controls) button.dataset.active = String(active.has(button.dataset.key!));
  const axis = (positive: string, negative: string) => Number(active.has(positive)) - Number(active.has(negative));
  const thrust: Thrust = [axis('KeyD', 'KeyA'), axis('KeyS', 'KeyW'), axis('KeyE', 'KeyQ')];
  if (!ready || thrust.every((v, i) => v === lastSent[i])) return;
  client.sendInput(thrust);
  lastSent = thrust;
}

function releaseControls() {
  keys.clear();
  pointers.clear();
  syncThrust();
}
window.addEventListener('keydown', (event) => {
  if (!keyCodes.has(event.code) || event.metaKey || event.ctrlKey || event.altKey) return;
  event.preventDefault();
  keys.add(event.code);
  syncThrust();
});
window.addEventListener('keyup', (event) => {
  if (keys.delete(event.code)) {
    event.preventDefault();
    syncThrust();
  }
});
window.addEventListener('blur', releaseControls);
document.addEventListener('visibilitychange', () => {
  if (document.hidden) releaseControls();
});
for (const button of controls) {
  button.addEventListener('pointerdown', (event) => {
    if (event.button !== 0) return;
    button.setPointerCapture(event.pointerId);
    pointers.set(event.pointerId, button.dataset.key!);
    syncThrust();
  });
  button.addEventListener('lostpointercapture', (event) => {
    pointers.delete(event.pointerId);
    syncThrust();
  });
  button.addEventListener('keydown', (event) => {
    if (event.code !== 'Space' && event.code !== 'Enter') return;
    event.preventDefault();
    keys.add(button.dataset.key!);
    syncThrust();
  });
  button.addEventListener('keyup', (event) => {
    if (event.code !== 'Space' && event.code !== 'Enter') return;
    event.preventDefault();
    keys.delete(button.dataset.key!);
    syncThrust();
  });
}

function draw(dt: number) {
  client.frame(dt);
  const time = client.renderTime();
  const pilots = [];
  let own: Axes | undefined;
  if (ready) {
    for (const id of client.entities.keys()) {
      const position = client.positionOf(id, time);
      if (!position) continue;
      const point = axes(position);
      const mine = id === client.me;
      if (mine) own = point;
      pilots.push({ id, own: mine, position: point });
    }
  }
  const current = gates[gate];
  if (own && current && Math.hypot(...own.map((p, i) => p - current[i])) < 1.5) setGate(gate + 1);
  const snapshot = ready ? client.entities.get(client.me)?.state : undefined;
  text(altitude, own ? own[2].toFixed(1) : '—');
  meter.value = own?.[2] ?? 0;
  text(cell, snapshot ? `#${snapshot.spatial.toString(16)}` : '—');
  text(group, snapshot ? `#${snapshot.group.toString(16)}` : '—');
  text(nearby, own ? String(pilots.length - 1) : '—');
  text(corrections, ready ? String(client.predictor?.stats.corrections ?? 0) : '—');
  range?.draw(pilots, own, dt, gate);
}

client.connect();
let previous = performance.now();
function frame(at: number) {
  draw(Math.min(at - previous, 100));
  previous = at;
  requestAnimationFrame(frame);
}
requestAnimationFrame(frame);
