import * as THREE from 'three';
import { colorOf, type Look, type MapData } from '../game.ts';

export type Point = { x: number; y: number; z: number };
export type Unit = Look & {
  id: number;
  name: string;
  group: number;
  spatial: number;
  point: Point;
  raw: Point;
};
type Screen = { x: number; y: number };
const SAND = 0xb5a080;
const GRASS = 0x6f864b;
const WATER = 0x377f83;
const STONE = 0x8b8b78;

const painter = new THREE.Object3D();
const ease = (dt: number, rate: number) => 1 - Math.exp(-dt / rate);
const color = new THREE.Color();
const stamp = (target: THREE.InstancedMesh, index: number, x: number, y: number, z: number, pitch = 0, yaw = 0) => {
  painter.position.set(x, z, y);
  painter.rotation.set(pitch, yaw, 0, 'YXZ');
  painter.updateMatrix();
  target.setMatrixAt(index, painter.matrix);
};
const tint = (mesh: THREE.InstancedMesh, i: number, rgb: number) => mesh.setColorAt(i, color.setHex(rgb));
function clear(group: THREE.Group) {
  for (const node of group.children) {
    if (node instanceof THREE.InstancedMesh) node.dispose();
    if (node instanceof THREE.Mesh || node instanceof THREE.LineSegments) {
      node.geometry.dispose();
      (node.material as THREE.Material).dispose();
    }
  }
  group.clear();
}

/** A few instanced meshes keep a field full of bots cheap to draw. */
function figures(scene: THREE.Scene) {
  const parts = [
    new THREE.CapsuleGeometry(0.226, 0.22, 3, 8),
    new THREE.SphereGeometry(0.225, 10, 8),
    new THREE.SphereGeometry(0.23, 10, 8, 0, 2 * Math.PI, 0, Math.PI * 0.49),
    new THREE.BoxGeometry(0.29, 0.36, 0.095),
    new THREE.CapsuleGeometry(0.081, 0.30, 2, 6),
    new THREE.CapsuleGeometry(0.081, 0.30, 2, 6),
  ];
  const material = new THREE.MeshStandardMaterial({ roughness: 0.83 });
  const ring = new THREE.RingGeometry(0.38, 0.425, 24);
  ring.rotateX(-Math.PI / 2);
  const ringMaterial = new THREE.MeshBasicMaterial({ side: THREE.DoubleSide });
  const ghost = new THREE.CapsuleGeometry(0.26, 0.89, 3, 8);
  const ghostMaterial = new THREE.MeshBasicMaterial({ color: 0xffdc90, wireframe: true, transparent: true, opacity: 0.52, depthWrite: false });
  const shadow = new THREE.CircleGeometry(0.29, 12);
  shadow.rotateX(-Math.PI / 2);
  const shadowMaterial = new THREE.MeshBasicMaterial({ color: 0x202719, transparent: true, opacity: 0.28, depthWrite: false });
  const poses = new Map<number, { x: number; y: number; angle: number; stride: number }>();
  let capacity = 0;
  let meshes: THREE.InstancedMesh[] = [];
  let rings: THREE.InstancedMesh;
  let ghosts: THREE.InstancedMesh;
  let shadows: THREE.InstancedMesh;

  return (units: Map<number, Unit>, groups: boolean, raw: boolean, groupColor: (id: number) => number, dt: number) => {
    if (units.size > capacity || !capacity) {
      for (const old of meshes) { scene.remove(old); old.dispose(); }
      if (capacity) {
        scene.remove(rings, ghosts, shadows);
        rings.dispose();
        ghosts.dispose();
        shadows.dispose();
      }
      capacity = Math.max(64, 2 ** Math.ceil(Math.log2(units.size || 1)));
      meshes = parts.map((geometry) => {
        const mesh = new THREE.InstancedMesh(geometry, material, capacity);
        mesh.receiveShadow = true;
        mesh.frustumCulled = false;
        return mesh;
      });
      rings = new THREE.InstancedMesh(ring, ringMaterial, capacity);
      ghosts = new THREE.InstancedMesh(ghost, ghostMaterial, capacity);
      shadows = new THREE.InstancedMesh(shadow, shadowMaterial, capacity);
      rings.frustumCulled = ghosts.frustumCulled = shadows.frustumCulled = false;
      scene.add(...meshes, rings, ghosts, shadows);
    }
    let i = 0;
    for (const unit of units.values()) {
      const { x, y, z } = unit.point;
      const pose = poses.get(unit.id) ?? { x, y, angle: -Math.PI / 4, stride: 0 };
      const dx = x - pose.x, dy = y - pose.y;
      const distance = Math.hypot(dx, dy);
      if (distance > 0.001 && distance < 2) {
        const turn = Math.atan2(-dx, -dy) - pose.angle;
        pose.angle += Math.atan2(Math.sin(turn), Math.cos(turn)) * ease(dt, 45);
        pose.stride += distance * 9;
      }
      pose.x = x;
      pose.y = y;
      poses.set(unit.id, pose);
      const yaw = pose.angle;
      const offset = (side: number, back: number) => [x + side * Math.cos(yaw) + back * Math.sin(yaw), y - side * Math.sin(yaw) + back * Math.cos(yaw)];
      const lift = unit.dead ? 0.5 : 1;
      const cloth = unit.dead ? 0x77756d : colorOf(unit.id);
      stamp(meshes[0], i, x, y, z + 0.70 * lift, 0, yaw);
      stamp(meshes[1], i, x, y, z + 1.12 * lift, 0, yaw);
      stamp(meshes[2], i, x, y, z + 1.17 * lift, 0, yaw);
      const [shieldX, shieldY] = offset(0, 0.195);
      stamp(meshes[3], i, shieldX, shieldY, z + 0.73 * lift, 0, yaw);
      const stride = distance > 0.001 && distance < 2 ? Math.sin(pose.stride) * 0.52 : 0;
      for (const side of [-1, 1]) {
        const [legX, legY] = offset(side * 0.106, 0);
        stamp(meshes[side < 0 ? 4 : 5], i, legX, legY, z + 0.245 * lift, side * stride, yaw);
      }
      for (const [part, rgb] of [cloth, 0xd9b69b, unit.bot ? 0x8a9089 : 0xc3bb9d, 0xa98453, 0x27383a, 0x27383a].entries()) {
        tint(meshes[part], i, rgb);
      }
      if (groups) {
        stamp(rings, i, x, y, z + 0.036);
        tint(rings, i, groupColor(unit.group));
      }
      if (raw) stamp(ghosts, i, unit.raw.x, unit.raw.y, unit.raw.z + 0.70, 0, yaw);
      stamp(shadows, i, x + 0.055, y + 0.039, z + 0.026);
      i++;
    }
    for (const id of poses.keys()) if (!units.has(id)) poses.delete(id);
    meshes.forEach((mesh) => { mesh.count = i; mesh.instanceMatrix.needsUpdate = true; if (mesh.instanceColor) mesh.instanceColor.needsUpdate = true; });
    rings.count = groups ? i : 0;
    ghosts.count = raw ? i : 0;
    shadows.count = i;
    rings.instanceMatrix.needsUpdate = ghosts.instanceMatrix.needsUpdate = shadows.instanceMatrix.needsUpdate = true;
    if (rings.instanceColor) rings.instanceColor.needsUpdate = true;
  };
}

export function createScene(host: HTMLElement) {
  const renderer = new THREE.WebGLRenderer({ antialias: new URLSearchParams(location.search).get('aa') !== '0' });
  renderer.setPixelRatio(Math.min(window.devicePixelRatio || 1, 2));
  renderer.shadowMap.enabled = true;
  renderer.shadowMap.type = THREE.PCFShadowMap;
  renderer.shadowMap.autoUpdate = false;
  host.append(renderer.domElement);
  const hud = document.createElement('canvas');
  hud.setAttribute('aria-hidden', 'true');
  host.append(hud);
  const ink = hud.getContext('2d')!;
  const scene = new THREE.Scene();
  const sky = 0xa6b8a7;
  scene.background = new THREE.Color(sky);
  scene.fog = new THREE.Fog(sky, 34, 87);
  scene.add(new THREE.HemisphereLight(0xe5ead2, 0x657161, 1.55));
  const sun = new THREE.DirectionalLight(0xffe3b4, 2.1);
  sun.position.set(17, 42, 24);
  sun.target.position.set(32, 0, 32);
  sun.castShadow = true;
  sun.shadow.mapSize.set(2048, 2048);
  Object.assign(sun.shadow.camera, { left: -40, right: 40, top: 40, bottom: -40, far: 96 });
  sun.shadow.normalBias = 0.018;
  scene.add(sun, sun.target);
  const terrain = new THREE.Group();
  scene.add(terrain);
  const setFigures = figures(scene);
  const camera = new THREE.PerspectiveCamera(49, 1, 0.15, 140);
  const eye = new THREE.Vector3(), look = new THREE.Vector3(), projected = new THREE.Vector3();
  const plane = new THREE.Plane(new THREE.Vector3(0, 1, 0), 0);
  const ray = new THREE.Raycaster();
  const ndc = new THREE.Vector2();
  let width = 1, height = 1;
  let yaw = -Math.PI / 4, pitch = 0.60, distance = 20;
  let cameraReady = false;
  new ResizeObserver(() => {
    width = Math.max(1, host.clientWidth);
    height = Math.max(1, host.clientHeight);
    renderer.setSize(width, height, false);
    const ratio = renderer.getPixelRatio();
    hud.width = Math.ceil(width * ratio);
    hud.height = Math.ceil(height * ratio);
    ink.setTransform(ratio, 0, 0, ratio, 0, 0);
    camera.aspect = width / height;
    camera.updateProjectionMatrix();
  }).observe(host);

  function setMap(map: MapData) {
    clear(terrain);
    const planeGeo = new THREE.PlaneGeometry(1, 1);
    planeGeo.rotateX(-Math.PI / 2);
    const tile = new THREE.InstancedMesh(planeGeo, new THREE.MeshStandardMaterial({ roughness: 0.9 }), map.tiles.length);
    tile.receiveShadow = true;
    const walls = map.tiles.filter((v) => v === 3).length;
    const wall = new THREE.InstancedMesh(new THREE.BoxGeometry(1, 1.9, 1), new THREE.MeshStandardMaterial({ roughness: 0.91 }), walls);
    const coping = new THREE.InstancedMesh(new THREE.BoxGeometry(1.013, 0.16, 1.013), new THREE.MeshStandardMaterial({ color: 0xaba88d }), walls);
    const teeth = new THREE.InstancedMesh(new THREE.BoxGeometry(0.53, 0.32, 0.53), new THREE.MeshStandardMaterial({ color: 0x9c9b84 }), walls);
    const water = new THREE.Mesh(new THREE.PlaneGeometry(map.width + 60, map.height + 60), new THREE.MeshStandardMaterial({ color: 0x899d82, roughness: 1 }));
    water.rotation.x = -Math.PI / 2;
    water.position.set(map.width / 2, -0.23, map.height / 2);
    terrain.add(water, tile, wall, coping, teeth);
    let w = 0;
    for (const [i, kind] of map.tiles.entries()) {
      const x = i % map.width, y = Math.floor(i / map.width);
      const noise = (((Math.imul(x + 123, 453) ^ Math.imul(y + 525, 991)) >>> 3) & 31) / 320;
      stamp(tile, i, x + 0.5, y + 0.5, kind === 2 ? -0.13 : 0);
      tile.setColorAt(i, color.setHex(kind === 2 ? WATER : kind === 1 ? SAND : GRASS).multiplyScalar(0.9 + noise));
      if (kind !== 3) continue;
      stamp(wall, w, x + 0.5, y + 0.5, 0.95);
      wall.setColorAt(w, color.setHex(STONE).multiplyScalar(0.9 + noise));
      stamp(coping, w, x + 0.5, y + 0.5, 1.84);
      stamp(teeth, w, x + 0.5, y + 0.5, 2.05);
      w++;
    }
    for (const mesh of [wall, coping, teeth]) mesh.castShadow = mesh.receiveShadow = true;
    renderer.shadowMap.needsUpdate = true;
  }

  function follow(point: Point, dt: number) {
    look.set(point.x + Math.sin(yaw) * 1.1, point.z + 0.35, point.y - Math.cos(yaw) * 1.1);
    const horizontal = distance * Math.cos(pitch);
    eye.set(point.x - Math.sin(yaw) * horizontal, point.z + 1 + distance * Math.sin(pitch), point.y + Math.cos(yaw) * horizontal);
    camera.position.lerp(eye, cameraReady ? ease(dt, 85) : 1);
    cameraReady = true;
    camera.lookAt(look);
    camera.updateMatrixWorld();
  }

  function project(point: Point): Screen | undefined {
    projected.set(point.x, point.z, point.y).project(camera);
    if (projected.z < -1 || projected.z > 1 || Math.abs(projected.x) > 1.2 || Math.abs(projected.y) > 1.2) return;
    return { x: (projected.x + 1) * width / 2, y: (1 - projected.y) * height / 2 };
  }

  function groundAt(x: number, y: number, z = 0): Point | undefined {
    ndc.set(x * 2 / width - 1, 1 - y * 2 / height);
    ray.setFromCamera(ndc, camera);
    plane.constant = -z;
    const hit = ray.ray.intersectPlane(plane, projected);
    if (hit) return { x: hit.x, y: hit.z, z };
  }

  return {
    scene, view: renderer.domElement, ink, setMap, follow, project, groundAt, setFigures,
    get yaw() { return yaw; },
    orbit(dx: number, dy: number) {
      yaw -= dx * 0.007;
      pitch = Math.max(0.35, Math.min(1.32, pitch + dy * 0.007));
    },
    zoom(delta: number) { distance = Math.max(7, Math.min(40, distance * Math.exp(delta * 0.001))); },
    draw() { renderer.render(scene, camera); ink.clearRect(0, 0, width, height); },
  };
}

export type GameScene = ReturnType<typeof createScene>;
