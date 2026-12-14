import '@fontsource/barlow-condensed/latin-600.css';
import './style.css';
import { WorldmeshClient, type Position } from '@worldmesh/client';
import { DebugPanel } from '@worldmesh/debug';
import { ABILITIES, abilitySender, combatTrace, combatUI } from '../combat-ui.ts';
import { lookOf, movementRules, nameOf, type Commands, type Components, type Events, type MapData, type Move, type MoveState, type Welcome } from '../game.ts';
import { sanitizeDir, setTickMs } from '../movement.ts';
import { overlays } from './overlays.ts';
import { createScene, type Point, type Unit } from './scene.ts';

const element = (id: string) => document.getElementById(id)!;
const text = (id: string, value: string) => {
  const el = element(id);
  if (el.textContent !== value) el.textContent = value;
};
const point = (p: Position): Point => ({ x: p.x, y: p.y, z: p.z ?? 0 });
const origin = { x: 32, y: 32, z: 0 };

function main() {
  const graphics = createScene(element('world'));
  const socketPath = import.meta.env.MODE === 'medieval-3d' ? '/ws/medieval-3d' : '/ws';
  const gateway = new URL(socketPath, location.href);
  gateway.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
  const gatewayUrl = import.meta.env.VITE_GATEWAY_URL ?? gateway.href;
  // Keep the current 3D entry point (including Vite's /3d.html).
  (element('second') as HTMLAnchorElement).href = location.href;
  let grid: MapData | undefined;
  const units = new Map<number, Unit>();
  let myTarget: number | null = null;
  let weapon: 'bow' | 'sword' = 'bow';
  let heldDir: Move = { dx: 0, dy: 0 };

  const client = new WorldmeshClient<Components, Events, Welcome, Move, Commands, MoveState>({
    url: gatewayUrl,
    prediction: movementRules(() => grid),
    shouldPredict: (own) => own.view.dead === undefined,
  }, {
    status: (status) => {
      if (status !== 'connected') {
        units.clear();
        text('status', status === 'connecting' ? 'Connecting to the world…' : 'Reconnecting to the world…');
      } else {
        text('status', 'Joining the world…');
        heldDir = { dx: 0, dy: 0 };
      }
    },
    welcome: (w) => {
      setTickMs(w.tick_ms);
      grid = w.game.map;
      units.clear();
      myTarget = null;
      display.clear();
      graphics.setMap(grid);
    },
    snapshot: (s) => display.sense(s.senses),
    removed: (id) => units.delete(id),
    handoff: (id, from, to) => display.handoff(id, from, to),
  });
  const panel = new DebugPanel({ client, traceNote: combatTrace });
  const display = overlays(graphics, panel);
  const use = abilitySender(client, () => client.entities.get(client.me)?.state.view.dead !== undefined);
  const log = combatUI(client, panel, display.event);
  Object.assign(window, { __client: client, __panel: panel, __scene: graphics });

  const keys = new Set<string>();
  const directions = new Set(['KeyW', 'KeyA', 'KeyS', 'KeyD', 'ArrowUp', 'ArrowLeft', 'ArrowDown', 'ArrowRight']);
  const mouse = { x: window.innerWidth / 2, y: window.innerHeight / 2 };
  let walking: number | undefined;
  let orbiting: number | undefined;
  let sentAt = 0;
  function sendMovement(force = false) {
    if (client.clockOffset === undefined || client.status !== 'connected') return;
    let x = 0, y = 0;
    const own = units.get(client.me);
    if (walking !== undefined && own) {
      const destination = graphics.groundAt(mouse.x, mouse.y, own.point.z);
      if (destination && Math.hypot(destination.x - own.point.x, destination.y - own.point.y) > 0.20) {
        x = destination.x - own.point.x;
        y = destination.y - own.point.y;
      }
    } else {
      const right = Number(keys.has('KeyD') || keys.has('ArrowRight')) - Number(keys.has('KeyA') || keys.has('ArrowLeft'));
      const forward = Number(keys.has('KeyW') || keys.has('ArrowUp')) - Number(keys.has('KeyS') || keys.has('ArrowDown'));
      x = right * Math.cos(graphics.yaw) + forward * Math.sin(graphics.yaw);
      y = right * Math.sin(graphics.yaw) - forward * Math.cos(graphics.yaw);
    }
    const length = Math.hypot(x, y);
    const [dx, dy] = length
      ? sanitizeDir(Math.fround(x / length * 0.9999), Math.fround(y / length * 0.9999))
      : [0, 0];
    if (Math.abs(dx - heldDir.dx) < 0.002 && Math.abs(dy - heldDir.dy) < 0.002) return;
    const now = performance.now();
    if (!force && now - sentAt < 50) return;
    sentAt = now;
    heldDir = { dx, dy };
    client.sendInput(heldDir);
  }

  function unitAt(x: number, y: number, includeSelf = false) {
    let best: Unit | undefined;
    let nearest = 20;
    for (const unit of units.values()) {
      if (!includeSelf && unit.id === client.me) continue;
      const p = graphics.project({ ...unit.point, z: unit.point.z + 0.83 });
      if (!p) continue;
      const dist = Math.hypot(p.x - x, p.y - y);
      if (dist < nearest) { nearest = dist; best = unit; }
    }
    return best;
  }

  const hover = element('hover-tip');
  graphics.view.addEventListener('contextmenu', e => e.preventDefault());
  graphics.view.addEventListener('pointerdown', e => {
    mouse.x = e.clientX;
    mouse.y = e.clientY;
    if (e.button === 2) {
      myTarget = unitAt(mouse.x, mouse.y)?.id ?? null;
      return;
    }
    if (e.button !== 0 && e.button !== 1) return;
    e.preventDefault();
    graphics.view.setPointerCapture(e.pointerId);
    if (e.button === 1) orbiting = e.pointerId;
    else walking = e.pointerId;
    sendMovement(true);
  });
  window.addEventListener('pointermove', e => {
    if (orbiting === e.pointerId) graphics.orbit(e.clientX - mouse.x, e.clientY - mouse.y);
    mouse.x = e.clientX;
    mouse.y = e.clientY;
    const unit = e.target === graphics.view && walking === undefined && orbiting === undefined
      ? unitAt(mouse.x, mouse.y, true) : undefined;
    hover.hidden = !unit;
    if (unit) {
      const target = unit.target !== null ? ` · after ${nameOf(unit.target, false)}` : '';
      hover.textContent = `${unit.name}${unit.id === client.me ? ' (you)' : ''} · hp ${unit.hp}/100${target}\nSimulated by ${panel.groupName(unit.group)}\nStanding in ${panel.spatialName(unit.spatial)}`;
      hover.style.left = `${Math.min(mouse.x + 13, window.innerWidth - hover.offsetWidth - 4)}px`;
      hover.style.top = `${Math.max(4, mouse.y - hover.offsetHeight - 10)}px`;
    }
  });
  graphics.view.addEventListener('lostpointercapture', e => {
    if (walking === e.pointerId) walking = undefined;
    if (orbiting === e.pointerId) orbiting = undefined;
    sendMovement(true);
  });
  graphics.view.addEventListener('wheel', e => {
    e.preventDefault();
    graphics.zoom(e.deltaY);
  }, { passive: false });

  window.addEventListener('keydown', e => {
    if (e.target instanceof HTMLInputElement || e.target instanceof HTMLSelectElement || e.metaKey || e.ctrlKey || e.altKey) return;
    if (directions.has(e.code)) {
      e.preventDefault();
      keys.add(e.code);
      sendMovement(true);
      return;
    }
    if (e.repeat) return;
    if (e.code === 'KeyQ') weapon = weapon === 'bow' ? 'sword' : 'bow';
    if (e.code === 'Escape') myTarget = null;
    if (e.code === 'KeyF') {
      const own = units.get(client.me);
      const aim = own && graphics.groundAt(mouse.x, mouse.y, own.point.z);
      if (!own || !aim) return;
      if (Math.hypot(aim.x - own.point.x, aim.y - own.point.y) > ABILITIES.fireball.range) log('Too far for a fireball (10 tiles)');
      else if (!use('fireball', { point: [aim.x, aim.y] })) log('Fireball not ready yet');
    }
  });
  window.addEventListener('keyup', e => {
    if (keys.delete(e.code)) sendMovement(true);
  });
  window.addEventListener('blur', () => {
    keys.clear();
    walking = orbiting = undefined;
    sendMovement(true);
  });

  let last = performance.now();
  function frame(now: number) {
    const start = performance.now();
    const dt = Math.min(now - last, 100);
    last = now;
    client.frame(dt);
    const time = client.renderTime();
    if (client.status === 'connected' && grid) {
      for (const [id, { state }] of client.entities) {
        const drawn = client.positionOf(id, time);
        if (!drawn) continue;
        units.set(id, {
          ...lookOf(state), id, name: nameOf(id, state.kind === 'bot'), group: state.group, spatial: state.spatial,
          point: point(drawn), raw: point(state),
        });
      }
    }
    const mine = units.get(client.me);
    graphics.follow(mine?.point ?? origin, dt);
    sendMovement();
    const target = myTarget === null ? undefined : units.get(myTarget);
    if (!target || target.dead) myTarget = null;
    const selected = myTarget === null ? undefined : target;
    const outOfRange = !!(mine && selected && Math.hypot(selected.point.x - mine.point.x, selected.point.y - mine.point.y) > ABILITIES[weapon].range - 0.15);
    if (selected && !outOfRange) use(weapon, { entity: selected.id });
    graphics.setFigures(units, panel.overlays.groups, panel.overlays.ghosts, (id) => panel.groupColor(id), dt);
    display.draw({ units, mine, target: selected, reach: ABILITIES[weapon].range, outOfRange,
      shape: client.world?.view, renderTime: time, tickMs: client.tickMs }, now);
    if (mine) {
      const { x, y, z } = mine.point;
      text('status', `Online · tick ${client.lastTick} · ${units.size} in view · (${x.toFixed(1)}, ${y.toFixed(1)}, ${z.toFixed(1)})`);
      text('player', `HP ${mine.hp}/100 · ${panel.groupName(mine.group)} · ${panel.spatialName(mine.spatial)}`);
    }
    text('weapon', mine?.dead ? 'You died. Respawning in town…' :
      `${weapon === 'bow' ? 'Bow' : 'Sword'} · ${ABILITIES[weapon].range} tiles${selected ? ` · ${selected.name}${outOfRange ? ' (out of range)' : ''}` : ''}`);
    panel.recordFrame(performance.now() - start);
    requestAnimationFrame(frame);
  }
  client.connect();
  requestAnimationFrame(frame);
}
try {
  main();
} catch (error) {
  console.error(error);
  text('graphics-error', 'WebGL 2 is needed to display the 3D example.');
  element('graphics-error').hidden = false;
}
