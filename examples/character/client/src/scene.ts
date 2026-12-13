import * as THREE from 'three';
import type { Axes, Solid } from './movement.ts';

type Runner = { id: number; own: boolean; position: Axes; grounded: boolean };
type Avatar = {
  body: THREE.Group;
  limbs: THREE.Group[];
  last: Axes;
  stride: number;
};
const start: Axes = [12, 19, 0];
const stone = new THREE.MeshStandardMaterial({ color: 0xb5af9e, roughness: 0.92 });
const surfaces = {
  stair: new THREE.MeshStandardMaterial({ color: 0x919e9d, roughness: 0.84 }),
  deck: new THREE.MeshStandardMaterial({ color: 0xa39b81, roughness: 0.82 }),
  barrier: new THREE.MeshStandardMaterial({ color: 0xa94d28, roughness: 0.75 }),
};
const lineMaterial = new THREE.LineBasicMaterial({ color: 0x374951, transparent: true, opacity: 0.42 });

// The simulation uses z-up. Map to the scene's y-up convention at draw time.
function place(object: THREE.Object3D, [x, y, z]: Axes) {
  object.position.set(x, z, y);
}

const torsoGeometry = new THREE.CapsuleGeometry(0.25, 0.20, 4, 10);
const headGeometry = new THREE.SphereGeometry(0.215, 16, 10);
const helmetGeometry = new THREE.SphereGeometry(0.234, 16, 10, 0, Math.PI * 2, 0, Math.PI * 0.57);
const limbGeometry = new THREE.CapsuleGeometry(0.091, 0.26, 4, 8);
const legGeometry = new THREE.CapsuleGeometry(0.091, 0.38, 4, 8);
const bootGeometry = new THREE.BoxGeometry(0.18, 0.13, 0.31);
const bagGeometry = new THREE.BoxGeometry(0.27, 0.33, 0.12);
const coat = new THREE.MeshStandardMaterial({ color: 0xc86c37, roughness: 0.8 });
const otherCoat = new THREE.MeshStandardMaterial({ color: 0x227c87, roughness: 0.8 });
const pants = new THREE.MeshStandardMaterial({ color: 0x273b47, roughness: 0.92 });
const skin = new THREE.MeshStandardMaterial({ color: 0xbc8c6e, roughness: 0.82 });
const trim = new THREE.MeshStandardMaterial({ color: 0xe1d8bd, roughness: 0.8 });

function mesh(geo: THREE.BufferGeometry, material: THREE.Material, x: number, y: number, z: number) {
  const object = new THREE.Mesh(geo, material);
  object.position.set(x, y, z);
  object.castShadow = true;
  object.receiveShadow = true;
  return object;
}

function makeAvatar(runner: Runner): Avatar {
  const body = new THREE.Group();
  const jacket = runner.own ? coat : otherCoat;
  body.add(
    mesh(torsoGeometry, jacket, 0, 1.01, 0),
    mesh(headGeometry, skin, 0, 1.39, -0.035),
    mesh(helmetGeometry, jacket, 0, 1.44, -0.035),
    mesh(bagGeometry, trim, 0, 1.02, 0.218),
  );
  const limbs = [];
  for (const side of [-1, 1]) {
    const leg = new THREE.Group();
    leg.position.set(side * 0.13, 0.67, 0);
    leg.add(mesh(legGeometry, pants, 0, -0.29, 0), mesh(bootGeometry, pants, 0, -0.6, -0.055));
    const arm = new THREE.Group();
    arm.position.set(side * 0.286, 1.16, 0);
    arm.rotation.z = side * 0.06;
    arm.add(mesh(limbGeometry, jacket, 0, -0.19, 0));
    body.add(leg, arm);
    limbs.push(leg, arm);
  }
  place(body, runner.position);
  return { body, limbs, last: runner.position, stride: 0 };
}

function animate(avatar: Avatar, runner: Runner, dt: number) {
  const [x, y] = runner.position;
  const dx = x - avatar.last[0];
  const dy = y - avatar.last[1];
  const distance = Math.hypot(dx, dy);
  if (distance > 0.001 && distance < 2) {
    const heading = Math.atan2(-dx, -dy);
    const turn = heading - avatar.body.rotation.y;
    const shortest = Math.atan2(Math.sin(turn), Math.cos(turn));
    avatar.body.rotation.y += shortest * (1 - Math.exp(-dt / 55));
    avatar.stride += distance * 6.5;
  }
  const stride = runner.grounded ? (distance > 0.001 ? Math.sin(avatar.stride) * 0.53 : 0) : -0.26;
  const blend = 1 - Math.exp(-dt / 65);
  for (const [i, limb] of avatar.limbs.entries()) {
    const direction = i === 0 || i === 3 ? 1 : -1;
    limb.rotation.x += (stride * direction - limb.rotation.x) * blend;
  }
  place(avatar.body, runner.position);
  avatar.last = runner.position;
}

export function createYard(host: HTMLElement) {
  const renderer = new THREE.WebGLRenderer({ antialias: true });
  renderer.setPixelRatio(Math.min(window.devicePixelRatio, 2));
  renderer.shadowMap.enabled = true;
  renderer.shadowMap.type = THREE.PCFShadowMap;
  renderer.domElement.setAttribute('aria-hidden', 'true');
  host.append(renderer.domElement);

  const scene = new THREE.Scene();
  scene.background = new THREE.Color(0x9ebbc3);
  scene.fog = new THREE.Fog(0x9ebbc3, 27, 72);
  scene.add(new THREE.HemisphereLight(0xe6f1ed, 0x9c7760, 2.25));
  const sun = new THREE.DirectionalLight(0xffe5bc, 2.05);
  sun.position.set(0, 27, 7);
  sun.target.position.set(12, 0, 12);
  sun.castShadow = true;
  sun.shadow.mapSize.set(1024, 1024);
  Object.assign(sun.shadow.camera, { left: -18, right: 18, top: 18, bottom: -18, near: 0.1, far: 52 });
  sun.shadow.normalBias = 0.025;
  scene.add(sun, sun.target);

  const ground = mesh(new THREE.BoxGeometry(24, 0.2, 24), stone, 12, -0.1, 12);
  const apron = mesh(new THREE.BoxGeometry(110, 0.2, 110),
    new THREE.MeshStandardMaterial({ color: 0xbbc5b7, roughness: 1 }), 12, -0.32, 12);
  scene.add(ground, apron);
  const grid = new THREE.GridHelper(24, 12, 0x829396, 0x9aa6a2);
  grid.position.set(12, 0.006, 12);
  scene.add(grid);
  // Flat paint picks out the path up the steps and the central hurdle.
  const paint = new THREE.MeshBasicMaterial({ color: 0xf0e2ba });
  for (const [x, y, width, depth] of [[7.5, 16.4, 2.8, 0.13], [12, 15.4, 2.4, 0.1], [12, 18, 0.09, 2.0]]) {
    const stripe = new THREE.Mesh(new THREE.PlaneGeometry(width, depth), paint);
    stripe.rotation.x = -Math.PI / 2;
    stripe.position.set(x, 0.011, y);
    scene.add(stripe);
  }

  const level = new THREE.Group();
  scene.add(level);
  const obstacles: THREE.Mesh[] = [];
  function setSolids(solids: Solid[]) {
    for (const old of level.children) {
      if (old instanceof THREE.Mesh || old instanceof THREE.LineSegments) old.geometry.dispose();
    }
    level.clear();
    obstacles.length = 0;
    for (const { min, max, surface } of solids) {
      const [width, length, height] = max.map((end, axis) => end - min[axis]);
      const geometry = new THREE.BoxGeometry(width, height, length);
      const block = mesh(geometry, surfaces[surface], min[0] + width / 2, min[2] + height / 2, min[1] + length / 2);
      const edges = new THREE.LineSegments(new THREE.EdgesGeometry(geometry), lineMaterial);
      edges.position.copy(block.position);
      level.add(block, edges);
      obstacles.push(block);
    }
    level.updateMatrixWorld(true);
  }

  const camera = new THREE.PerspectiveCamera(50, 1, 0.1, 100);
  const look = new THREE.Vector3();
  const focus = new THREE.Vector3();
  const eye = new THREE.Vector3();
  const direction = new THREE.Vector3();
  const ray = new THREE.Raycaster();
  const avatars = new Map<number, Avatar>();
  let yaw = 0;
  let pitch = 0.56;
  let hasCamera = false;
  new ResizeObserver(() => {
    const { clientWidth: width, clientHeight: height } = host;
    if (!width || !height) return;
    renderer.setSize(width, height, false);
    camera.aspect = width / height;
    camera.updateProjectionMatrix();
  }).observe(host);

  function draw(runners: Runner[], own: Axes | undefined, dt: number) {
    const visible = new Set<number>();
    for (const runner of runners) {
      visible.add(runner.id);
      let avatar = avatars.get(runner.id);
      if (!avatar) {
        avatar = makeAvatar(runner);
        avatars.set(runner.id, avatar);
        scene.add(avatar.body);
      }
      animate(avatar, runner, dt);
    }
    for (const [id, avatar] of avatars) {
      if (visible.has(id)) continue;
      scene.remove(avatar.body);
      avatars.delete(id);
    }

    const [x, y, z] = own ?? start;
    const distance = camera.aspect < 1 ? 8.7 : 9.2;
    const horizontal = distance * Math.cos(pitch);
    focus.set(x, z + 1.25, y);
    look.set(x + Math.sin(yaw) * 1.5, z + 1.9, y - Math.cos(yaw) * 1.5);
    eye.set(x - Math.sin(yaw) * horizontal, z + 1.4 + Math.sin(pitch) * distance, y + Math.cos(yaw) * horizontal);
    // Pull the camera in when a wall or the underside of a platform would hide the player.
    direction.subVectors(eye, focus);
    ray.far = direction.length();
    ray.set(focus, direction.normalize());
    const hit = ray.intersectObjects(obstacles, false)[0];
    if (hit) eye.copy(focus).addScaledVector(direction, Math.max(0.15, hit.distance - 0.22));
    camera.position.lerp(eye, !hasCamera || hit ? 1 : 1 - Math.exp(-dt / 85));
    hasCamera = true;
    camera.lookAt(look);
    renderer.render(scene, camera);
  }

  return {
    draw,
    setSolids,
    get yaw() { return yaw; },
    orbit(dx: number, dy: number) {
      yaw -= dx * 0.006;
      pitch = Math.max(0.20, Math.min(1.1, pitch + dy * 0.006));
    },
  };
}
