import * as THREE from 'three';
import type { Assignment, SenseDebug, ViewShape } from '@worldmesh/client';
import type { DebugPanel } from '@worldmesh/debug';
import { ABILITIES } from '../combat-ui.ts';
import type { Happening } from '../game.ts';
import type { GameScene, Point, Unit } from './scene.ts';

const CELL_COLORS = [0xc5d4e4, 0x354957, 0xe0d2a9, 0x666079, 0xb7c3ab, 0x536777];
const MISS = { out_of_range: 'miss', blocked: 'blocked' };
const css = (rgb: number) => `#${rgb.toString(16).padStart(6, '0')}`;
const point = (x: number, y: number, z = 0): Point => ({ x, y, z });
const atHeight = (p: Point, z: number) => point(p.x, p.y, p.z + z);

function chunks(a: Assignment, layer: number) {
  const offset = layer * a.chunks_x * a.chunks_y;
  return a.owners.slice(offset, offset + a.chunks_x * a.chunks_y).map((owner, i) => ({
    owner, x: (i % a.chunks_x) * a.chunk_size, y: Math.floor(i / a.chunks_x) * a.chunk_size,
  }));
}

class Lines {
  private coords: number[] = [];
  private colors: number[] = [];
  private color = new THREE.Color();
  private geometry = new THREE.BufferGeometry();
  readonly object: THREE.LineSegments;
  constructor(opacity: number) {
    this.object = new THREE.LineSegments(this.geometry, new THREE.LineBasicMaterial({
      vertexColors: true, transparent: opacity < 1, opacity, depthWrite: false,
    }));
    this.object.frustumCulled = false;
  }

  reset() { this.coords.length = 0; this.colors.length = 0; }

  segment(a: Point, b: Point, rgb: number) {
    this.coords.push(a.x, a.z, a.y, b.x, b.z, b.y);
    const { r, g, b: blue } = this.color.setHex(rgb);
    this.colors.push(r, g, blue, r, g, blue);
  }

  box(min: Point, max: Point, rgb: number) {
    const corners = [min, point(max.x, min.y, min.z), point(max.x, max.y, min.z), point(min.x, max.y, min.z)];
    for (const [i, a] of corners.entries()) {
      const b = corners[(i + 1) % 4];
      const top = point(a.x, a.y, max.z);
      this.segment(a, b, rgb);
      this.segment(top, point(b.x, b.y, max.z), rgb);
      this.segment(a, top, rgb);
    }
  }

  arc(center: Point, radius: number, rgb: number, start = 0, end = 2 * Math.PI, axis = 2, steps = 28) {
    const at = (a: number) => {
      const c = Math.cos(a) * radius, s = Math.sin(a) * radius;
      return point(center.x + (axis === 0 ? 0 : c), center.y + (axis === 1 ? 0 : axis === 2 ? s : c), center.z + (axis === 2 ? 0 : s));
    };
    let prev = at(start);
    for (let n = 1; n <= steps; n++) {
      const next = at(start + (end - start) * n / steps);
      this.segment(prev, next, rgb);
      prev = next;
    }
  }

  flush() {
    let p = this.geometry.getAttribute('position');
    if (!p || p.array.length < this.coords.length) {
      // Allocate by capacity, then update the active range without creating a GPU buffer per frame.
      const capacity = 3 * Math.max(64, 2 ** Math.ceil(Math.log2(this.coords.length / 3 || 1)));
      this.geometry.dispose();
      this.geometry = new THREE.BufferGeometry();
      this.object.geometry = this.geometry;
      this.geometry.setAttribute('position', p = new THREE.BufferAttribute(new Float32Array(capacity), 3).setUsage(THREE.DynamicDrawUsage));
      this.geometry.setAttribute('color', new THREE.BufferAttribute(new Float32Array(capacity), 3).setUsage(THREE.DynamicDrawUsage));
    }
    const c = this.geometry.getAttribute('color');
    p.array.set(this.coords);
    c.array.set(this.colors);
    p.needsUpdate = c.needsUpdate = true;
    this.geometry.setDrawRange(0, this.coords.length / 3);
  }
}

type Frame = {
  units: Map<number, Unit>;
  mine: Unit | undefined;
  target: Unit | undefined;
  reach: number;
  outOfRange: boolean;
  shape: ViewShape | undefined;
  renderTime: number;
  tickMs: number;
};

export function overlays(scene: GameScene, panel: DebugPanel) {
  const cells = new THREE.Group();
  const boundaries = new Lines(0.29);
  const hints = new Lines(0.60);
  const action = new Lines(1);
  scene.scene.add(cells, boundaries.object, hints.object, action.object);
  const shades = new Map<number, number>();
  const labelPositions = new Map<number, Point>();
  const senses = new Map<number, { at: number; sense: SenseDebug }>();
  const handoffs = new Map<number, { at: number; from: number; to: number }>();
  let effects: Happening[] = [];
  let current: Assignment | undefined;
  let currentLayer = -1;
  let minimapAt = 0;
  const pose = new THREE.Object3D();
  const tint = new THREE.Color();
  const shade = (id: number) => shades.get(id) ?? 0x54574e;

  function setCells(a: Assignment, layer: number) {
    const tiles = chunks(a, layer);
    const cs = a.chunk_size;
    if (!tiles.length) return;
    for (const child of cells.children) if (child instanceof THREE.InstancedMesh) {
      child.dispose();
      child.geometry.dispose();
      (child.material as THREE.Material).dispose();
    }
    cells.clear();
    shades.clear();
    labelPositions.clear();
    for (const [i, id] of a.spatial.entries()) shades.set(id, CELL_COLORS[i % CELL_COLORS.length]);
    const geo = new THREE.PlaneGeometry(cs, cs);
    geo.rotateX(-Math.PI / 2);
    const surface = new THREE.InstancedMesh(geo, new THREE.MeshBasicMaterial({
      transparent: true, opacity: 0.21, depthWrite: false,
    }), tiles.length);
    const centres = new Map<number, { x: number; y: number; count: number }>();
    for (const [i, { owner, x, y }] of tiles.entries()) {
      const cx = x + cs / 2, cy = y + cs / 2;
      pose.position.set(cx, layer * cs + 0.018, cy);
      pose.updateMatrix();
      surface.setMatrixAt(i, pose.matrix);
      surface.setColorAt(i, tint.setHex(shade(owner)));
      const c = centres.get(owner) ?? { x: 0, y: 0, count: 0 };
      c.x += cx;
      c.y += cy;
      c.count++;
      centres.set(owner, c);
    }
    for (const [id, c] of centres) if (id) labelPositions.set(id, point(c.x / c.count, c.y / c.count, layer * cs + 1.6));
    cells.add(surface);

    boundaries.reset();
    const nx = a.chunks_x, ny = a.chunks_y, plane = nx * ny;
    const face = (corners: Point[], rgb: number) => {
      for (const [i, corner] of corners.entries()) boundaries.segment(corner, corners[(i + 1) % 4], rgb);
    };
    for (const [i, id] of a.owners.entries()) {
      if (!id) continue;
      const cx = i % nx, cy = Math.floor(i / nx) % ny, cz = Math.floor(i / plane);
      const x = cx * cs, y = cy * cs, z = cz * cs;
      const rgb = shade(id);
      const alongX = (px: number) => face([point(px, y, z), point(px, y + cs, z), point(px, y + cs, z + cs), point(px, y, z + cs)], rgb);
      const alongY = (py: number) => face([point(x, py, z), point(x + cs, py, z), point(x + cs, py, z + cs), point(x, py, z + cs)], rgb);
      const atZ = (pz: number) => face([point(x, y, pz), point(x + cs, y, pz), point(x + cs, y + cs, pz), point(x, y + cs, pz)], rgb);
      if (cx === 0 || !a.owners[i - 1]) alongX(x);
      if (cy === 0 || !a.owners[i - nx]) alongY(y);
      if (cz > 0 && !a.owners[i - plane]) atZ(z);
      if (cx === nx - 1 || a.owners[i + 1] !== id) alongX(x + cs);
      if (cy === ny - 1 || a.owners[i + nx] !== id) alongY(y + cs);
      if (a.owners[i + plane] !== id) atZ(z + cs);
    }
    boundaries.flush();
  }

  function map(a: Assignment, layer: number, frame: Frame, now: number) {
    if (!panel.overlays.view || !frame.shape || now - minimapAt < 100) return;
    minimapAt = now;
    const canvas = panel.minimap, w = 226, scale = w / (a.chunks_x * a.chunk_size);
    const h = Math.ceil(a.chunks_y * a.chunk_size * scale);
    const ratio = window.devicePixelRatio || 1;
    if (canvas.width !== Math.ceil(w * ratio) || canvas.height !== Math.ceil(h * ratio)) {
      canvas.width = Math.ceil(w * ratio);
      canvas.height = Math.ceil(h * ratio);
      canvas.style.width = `${w}px`;
      canvas.style.height = `${h}px`;
    }
    const ctx = canvas.getContext('2d')!;
    ctx.setTransform(ratio, 0, 0, ratio, 0, 0);
    ctx.clearRect(0, 0, w, h);
    for (const { owner, x, y } of chunks(a, layer)) {
      ctx.fillStyle = css(shade(owner));
      ctx.fillRect(x * scale, y * scale, a.chunk_size * scale, a.chunk_size * scale);
    }
    ctx.font = 'bold 11px system-ui';
    ctx.textAlign = 'center';
    for (const [id, p] of labelPositions) {
      ctx.strokeStyle = '#17201b';
      ctx.lineWidth = 3;
      const name = panel.short(id);
      ctx.strokeText(name, p.x * scale, p.y * scale);
      ctx.fillStyle = '#fff5e2';
      ctx.fillText(name, p.x * scale, p.y * scale);
    }
    for (const unit of frame.units.values()) {
      if (Math.floor(unit.point.z / a.chunk_size) !== layer) continue;
      ctx.fillStyle = unit === frame.mine ? '#fff' : css(panel.groupColor(unit.group));
      ctx.beginPath();
      ctx.arc(unit.point.x * scale, unit.point.y * scale, unit === frame.mine ? 3 : 2, 0, 2 * Math.PI);
      ctx.fill();
    }
    if (frame.mine) {
      const { x, y } = frame.mine.point;
      const { half_w, half_h } = frame.shape;
      ctx.strokeStyle = '#fff';
      ctx.lineWidth = 1.5;
      ctx.strokeRect((x - half_w) * scale, (y - half_h) * scale, half_w * 2 * scale, half_h * 2 * scale);
    }
  }

  function label(p: Point, text: string, rgb = 0xffffff, size = 12) {
    const pos = scene.project(p);
    if (!pos) return;
    const { ink } = scene;
    ink.font = `600 ${size}px system-ui, sans-serif`;
    ink.textAlign = 'center';
    ink.lineWidth = 3;
    ink.strokeStyle = '#191e15';
    ink.fillStyle = css(rgb);
    ink.strokeText(text, pos.x, pos.y);
    ink.fillText(text, pos.x, pos.y);
  }

  function draw(frame: Frame, now: number) {
    const { mine, shape, units, target } = frame;
    const a = panel.assignment;
    if (a) {
      const layer = Math.min((a.chunks_z || 1) - 1, Math.max(0, Math.floor((mine?.point.z ?? 0) / a.chunk_size)));
      if (!current || a.version !== current.version || a.term !== current.term || layer !== currentLayer) {
        current = a;
        currentLayer = layer;
        setCells(a, layer);
      }
      map(a, layer, frame, now);
    }
    cells.visible = boundaries.object.visible = panel.overlays.spatial;
    hints.reset();
    action.reset();
    if (panel.overlays.view && mine && shape?.shape === 'box') {
      const p = mine.point;
      hints.box(point(p.x - shape.half_w, p.y - shape.half_h, p.z - shape.half_d),
        point(p.x + shape.half_w, p.y + shape.half_h, p.z + shape.half_d), 0xfff4d8);
    }
    for (const [id, { at, sense }] of senses) {
      if (now - at > 300) { senses.delete(id); continue; }
      if (!panel.overlays.senses) continue;
      const p = point(sense.x, sense.y, sense.z ?? 0);
      for (let axis = 0; axis < 3; axis++) hints.arc(atHeight(p, 0.06), sense.r, 0xdad1ae, 0, Math.PI * 2, axis, 20);
    }
    if (mine && target) {
      hints.arc(atHeight(mine.point, 0.07), frame.reach, frame.outOfRange ? 0xd6d1b6 : 0xffffff);
      action.arc(atHeight(target.point, 0.05), 0.50, frame.outOfRange ? 0xddd2bb : 0xfe6850);
    }

    // Project names and health bars after the 3D pass.
    const annotations: { p: Point; message: string; color: number }[] = [];
    for (const [id, { at, from, to }] of handoffs) {
      const age = now - at;
      const unit = units.get(id);
      if (age > 1200 || !unit) { handoffs.delete(id); continue; }
      const color = panel.groupColor(to);
      action.arc(atHeight(unit.point, 0.10), 0.44 + age / 925, color);
      annotations.push({ p: atHeight(unit.point, 1.8), color, message: `${panel.short(from)} → ${panel.short(to)}` });
    }
    effects = effects.filter(ev => {
      const age = frame.renderTime - ev.tick * frame.tickMs;
      if (age < 0) return true;
      if (age >= 900) return false;
      const from = atHeight(units.get(ev.actor)?.point ?? (ev.k === 'used' ? point(ev.x, ev.y) : point(0, 0)), 0.95);
      if (ev.k === 'used') {
        const other = 'entity' in ev.target ? units.get(ev.target.entity) : undefined;
        const travel = Math.min(1, age / frame.tickMs);
        if (ev.ability === 'sword' && other && age < 180) {
          action.arc(atHeight(other.point, 0.85), 0.51, 0xfff4c9, -1 + age / 100, 0.7 + age / 100);
        } else if ('point' in ev.target) {
          const to = point(...ev.target.point, 0.06);
          if (travel < 1) {
            const orb = point(from.x + (to.x - from.x) * travel, from.y + (to.y - from.y) * travel, from.z * (1 - travel) + 0.25);
            action.arc(orb, 0.25, 0xff8d36);
            action.arc(orb, 0.25, 0xffcc52, 0, 2 * Math.PI, 0);
          } else if (age - frame.tickMs < 280) {
            const reach = ABILITIES.fireball.radius * Math.min(1, (age - frame.tickMs) / 180);
            action.arc(to, reach, 0xffa140);
            action.arc(atHeight(to, 0.23), reach * 0.87, 0xf5c161);
          }
        } else if (ev.ability === 'bow' && other && travel < 1) {
          const to = atHeight(other.point, 0.85);
          const lerp = (k: number) => point(from.x + (to.x - from.x) * k, from.y + (to.y - from.y) * k, from.z + (to.z - from.z) * k);
          action.segment(lerp(Math.max(0, travel - 0.15)), lerp(travel), 0xfff4c9);
        }
        return age < frame.tickMs + 280;
      }
      const other = units.get(ev.target);
      if (!other) return false;
      const color = ev.outcome === 'killed' ? 0xff7972 : ev.forwarded ? 0xffd465 : ev.from_group !== ev.to_group ? 0xf6ac76 : 0xffffff;
      const message = ev.outcome === 'hit' ? `-${ev.damage}` : ev.outcome === 'killed' ? 'KO' : MISS[ev.outcome];
      const p = atHeight(other.point, 1.85 + age / 720);
      annotations.push({ p, message, color });
      if (panel.overlays.groups && ev.from_group !== ev.to_group) {
        annotations.push({ p: atHeight(p, 0.32), message: `${panel.short(ev.from_group)} → ${panel.short(ev.to_group)}${ev.forwarded ? ' (forwarded)' : ''}`, color });
      }
      return true;
    });
    hints.flush();
    action.flush();
    scene.draw();

    if (panel.overlays.spatial) for (const [id, p] of labelPositions) {
      const stats = panel.processStats.get(id);
      label(p, panel.short(id), shade(id), 14);
      if (stats) label(atHeight(p, -0.45), `${stats.players} held · ${stats.viewers} watching`, 0xe2ddc3, 11);
    }
    for (const unit of units.values()) {
      const p = atHeight(unit.point, unit.dead ? 0.92 : 1.56);
      const screen = scene.project(p);
      if (!screen) continue;
      const { ink } = scene;
      ink.fillStyle = '#1b2119';
      ink.fillRect(screen.x - 16, screen.y - 2, 32, 4);
      if (unit.hp > 0) {
        ink.fillStyle = unit.hp > 35 ? '#8fbf68' : '#e37e62';
        ink.fillRect(screen.x - 15, screen.y - 1, 30 * unit.hp / 100, 2);
      }
      label(atHeight(p, 0.22), `${unit.name}${unit === mine ? ' (you)' : ''}${unit.dead ? ' · dead' : ''}`, unit === target ? 0xffcb7b : 0xfff3de, 11);
    }
    for (const note of annotations) label(note.p, note.message, note.color, 12);
  }

  return {
    draw,
    clear() { senses.clear(); handoffs.clear(); effects = []; },
    sense(list: SenseDebug[]) {
      const at = performance.now();
      for (const sense of list) senses.set(sense.id, { sense, at });
    },
    handoff(id: number, from: number, to: number) { handoffs.set(id, { at: performance.now(), from, to }); },
    event(ev: Happening) { effects.push(ev); },
  };
}
