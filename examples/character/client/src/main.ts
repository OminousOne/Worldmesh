import '@fontsource/barlow-condensed/latin-600.css';
import './style.css';
import { WorldmeshClient } from '@worldmesh/client';
import type { Position, PredictionRules } from '@worldmesh/client';
import { configureController, grounded, idle, simulateTick } from './movement.ts';
import type { Axes, Controller, Input, Motion, Solid, State, Tuning } from './movement.ts';
import { createYard } from './scene.ts';

function byId<T extends HTMLElement>(id: string) {
  return document.getElementById(id) as T;
}
function text(element: HTMLElement, value: string) {
  if (element.textContent !== value) element.textContent = value;
}
const axes = (p: Position): Axes => [p.x, p.y, p.z ?? 0];
const status = byId('connection');
const scene = byId('scene');
const altitude = byId<HTMLOutputElement>('altitude');
const contact = byId('contact');
const position = byId('position');
const cell = byId('cell');
const nearby = byId('nearby');
const corrections = byId('corrections');
const predict = byId<HTMLInputElement>('prediction');
const controls = [...document.querySelectorAll<HTMLButtonElement>('button[data-key]')];

let yard: ReturnType<typeof createYard> | undefined;
try {
  yard = createYard(scene);
} catch (error) {
  console.error(error);
  const notice = byId('graphics-error');
  notice.textContent = 'A browser with WebGL 2 is needed to display the yard.';
  notice.hidden = false;
}

type Visible = { motion: Motion };
type Welcome = { yard: Solid[]; controller: Tuning };
let controller: Controller | undefined;
const prediction: PredictionRules<State, Input, Visible> = {
  idle,
  isIdle: (input) => !input.x && !input.y && !input.jump,
  fromServer: (entity, input) => ({ position: axes(entity), motion: entity.view.motion ?? grounded, input }),
  simulateTick: (state, changes, until) =>
    controller ? simulateTick(state, changes, until ?? controller.substeps, controller) : state,
  position: ({ position: [x, y, z] }) => ({ x, y, z }),
};

const gateway = new URL('/ws', window.location.href);
gateway.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
let ready = false;
let lastSent = idle;
const client = new WorldmeshClient<Visible, {}, Welcome, Input, {}, State>(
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
      controller = configureController(game.yard, [world.width, world.height, world.depth ?? 16],
        game.controller, tick_ms, world.input_substeps);
      yard?.setSolids(controller.solids);
    },
    snapshot: () => {
      if (ready || !client.entities.has(client.me)) return;
      ready = true;
      status.dataset.state = 'online';
      text(status, 'Online');
      syncInput();
    },
  },
);
predict.addEventListener('change', () => {
  if (client.predictor) client.predictor.enabled = predict.checked;
});

const keyCodes = new Map([
  ['KeyW', 'KeyW'], ['ArrowUp', 'KeyW'], ['KeyA', 'KeyA'], ['ArrowLeft', 'KeyA'],
  ['KeyS', 'KeyS'], ['ArrowDown', 'KeyS'], ['KeyD', 'KeyD'], ['ArrowRight', 'KeyD'], ['Space', 'Space'],
]);
const keys = new Set<string>();
const pointers = new Map<number, string>();
const focusedButtons = new Set<string>();
function syncInput() {
  const active = new Set([...pointers.values(), ...focusedButtons]);
  for (const key of keys) active.add(keyCodes.get(key)!);
  for (const button of controls) button.dataset.active = String(active.has(button.dataset.key!));

  const side = Number(active.has('KeyD')) - Number(active.has('KeyA'));
  const forward = Number(active.has('KeyW')) - Number(active.has('KeyS'));
  const yaw = yard?.yaw ?? 0;
  const scale = 100 / Math.max(1, Math.hypot(side, forward));
  const input: Input = {
    x: Math.round((side * Math.cos(yaw) + forward * Math.sin(yaw)) * scale),
    y: Math.round((side * Math.sin(yaw) - forward * Math.cos(yaw)) * scale),
    jump: active.has('Space'),
  };
  if (!ready || (input.x === lastSent.x && input.y === lastSent.y && input.jump === lastSent.jump)) return;
  client.sendInput(input);
  lastSent = input;
}

function releaseControls() {
  keys.clear();
  pointers.clear();
  focusedButtons.clear();
  syncInput();
}
window.addEventListener('keydown', (event) => {
  if (!keyCodes.has(event.code) || event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey) return;
  if (event.code === 'Space' && event.target instanceof HTMLInputElement) return;
  event.preventDefault();
  keys.add(event.code);
  syncInput();
});
window.addEventListener('keyup', (event) => {
  if (keys.delete(event.code)) {
    event.preventDefault();
    syncInput();
  }
});
window.addEventListener('blur', releaseControls);
document.addEventListener('visibilitychange', () => {
  if (document.hidden) releaseControls();
});
for (const button of controls) {
  const key = button.dataset.key!;
  button.addEventListener('pointerdown', (event) => {
    if (event.button !== 0) return;
    button.setPointerCapture(event.pointerId);
    pointers.set(event.pointerId, key);
    syncInput();
  });
  button.addEventListener('lostpointercapture', (event) => {
    pointers.delete(event.pointerId);
    syncInput();
  });
  button.addEventListener('keydown', (event) => {
    if (event.code !== 'Space' && event.code !== 'Enter') return;
    event.preventDefault();
    focusedButtons.add(key);
    syncInput();
  });
  button.addEventListener('keyup', (event) => {
    if (event.code !== 'Space' && event.code !== 'Enter') return;
    event.preventDefault();
    focusedButtons.delete(key);
    syncInput();
  });
  button.addEventListener('blur', () => {
    if (focusedButtons.delete(key)) syncInput();
  });
}

let drag: { id: number; x: number; y: number } | undefined;
scene.addEventListener('pointerdown', (event) => {
  if (event.button !== 0 || drag) return;
  scene.setPointerCapture(event.pointerId);
  drag = { id: event.pointerId, x: event.clientX, y: event.clientY };
});
scene.addEventListener('pointermove', (event) => {
  if (drag?.id !== event.pointerId) return;
  yard?.orbit(event.clientX - drag.x, event.clientY - drag.y);
  drag = { id: drag.id, x: event.clientX, y: event.clientY };
  syncInput();
});
scene.addEventListener('lostpointercapture', (event) => {
  if (drag?.id === event.pointerId) drag = undefined;
});

function draw(dt: number) {
  client.frame(dt);
  const time = client.renderTime();
  const runners = [];
  let own: Axes | undefined;
  let onGround = true;
  if (ready) {
    for (const [id, entity] of client.entities) {
      const here = client.positionOf(id, time);
      if (!here) continue;
      const point = axes(here);
      const mine = id === client.me;
      let motion = entity.state.view.motion ?? grounded;
      if (mine) {
        own = point;
        if (client.predictor?.enabled) motion = client.predictor.predicted?.motion ?? motion;
        onGround = motion.grounded;
      }
      runners.push({ id, own: mine, position: point, grounded: motion.grounded });
    }
  }
  const snapshot = ready ? client.entities.get(client.me)?.state : undefined;
  text(altitude, own ? own[2].toFixed(2) : '—');
  text(contact, own ? onGround ? 'Grounded' : 'Airborne' : '—');
  text(position, own ? `${own[0].toFixed(1)}, ${own[1].toFixed(1)}` : '—');
  text(cell, snapshot ? `#${snapshot.spatial.toString(16)}` : '—');
  text(nearby, own ? String(runners.length - 1) : '—');
  text(corrections, ready ? String(client.predictor?.stats.corrections ?? 0) : '—');
  yard?.draw(runners, own, dt);
}

client.connect();
let previous = performance.now();
function frame(at: number) {
  draw(Math.min(at - previous, 100));
  previous = at;
  requestAnimationFrame(frame);
}
requestAnimationFrame(frame);
