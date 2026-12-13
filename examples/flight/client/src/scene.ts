import * as THREE from 'three';
import type { Axes } from './movement.ts';

export const gates: Axes[] = [[16, 16, 30], [16, 10, 36], [16, 5, 42]];
const start: Axes = [16, 24, 29];
const amber = 0xffbb5a;
const cyan = 0x6fe7f0;

type Pilot = { id: number; own: boolean; position: Axes };
type Drone = { object: THREE.Group; blades: THREE.Group[] };

// Worldmesh uses x and y for the ground and z for altitude. Three.js is y-up.
function place(object: THREE.Object3D, [x, y, z]: Axes) {
  object.position.set(x, z, y);
}

function panel(width: number, height: number, depth: number, color: number) {
  return new THREE.Mesh(
    new THREE.BoxGeometry(width, height, depth),
    new THREE.MeshStandardMaterial({ color, roughness: 0.68, metalness: 0.24 }),
  );
}

function addRange(scene: THREE.Scene) {
  const ground = panel(68, 0.7, 68, 0x25353b);
  ground.position.set(16, -0.36, 16);
  scene.add(ground);
  const groundGrid = new THREE.GridHelper(64, 32, 0x50717a, 0x344f58);
  groundGrid.position.set(16, 0.02, 16);
  scene.add(groundGrid);

  // The light blue plane is the boundary shared by the two Spatial Layer Cells.
  const boundaryGrid = new THREE.GridHelper(32, 8, 0x8ec2cf, 0x477483);
  boundaryGrid.material.transparent = true;
  boundaryGrid.material.opacity = 0.41;
  boundaryGrid.material.depthWrite = false;
  boundaryGrid.position.set(16, 32, 16);
  scene.add(boundaryGrid);
  const volume = new THREE.LineSegments(
    new THREE.EdgesGeometry(new THREE.BoxGeometry(32, 64, 32)),
    new THREE.LineBasicMaterial({ color: 0x548395, transparent: true, opacity: 0.35 }),
  );
  volume.position.set(16, 32, 16);
  scene.add(volume);

  for (const [x, y, height] of [[3, 7, 28], [29, 9, 35], [4, 26, 24], [28, 24, 25]]) {
    const shaft = panel(1.35, height, 1.35, 0x263640);
    shaft.position.set(x, height / 2, y);
    const platform = panel(4, 0.45, 4, 0x425662);
    platform.position.set(x, height, y);
    scene.add(shaft, platform);
    for (let z = 4; z < height; z += 4) {
      const brace = panel(1.65, 0.16, 1.65, 0x507180);
      brace.position.set(x, z, y);
      scene.add(brace);
    }
    const lamp = new THREE.Mesh(new THREE.BoxGeometry(0.38, 0.22, 0.38),
      new THREE.MeshBasicMaterial({ color: cyan }));
    lamp.position.set(x, height + 0.34, y);
    scene.add(lamp);
  }

  const deck = panel(12, 0.5, 5, 0x283c48);
  deck.position.set(16, 26, 24);
  scene.add(deck);
  for (const x of [13, 15, 17, 19]) {
    const pad = new THREE.Mesh(new THREE.RingGeometry(0.68, 0.74, 24),
      new THREE.MeshBasicMaterial({ color: amber, side: THREE.DoubleSide }));
    pad.rotation.x = -Math.PI / 2;
    pad.position.set(x, 26.26, 24);
    scene.add(pad);
  }
  for (const x of [10.2, 21.8]) {
    const cable = panel(0.12, 26, 0.12, 0x527782);
    cable.position.set(x, 13, 24);
    scene.add(cable);
  }
}

function addGates(scene: THREE.Scene) {
  const frame = new THREE.TorusGeometry(1.65, 0.095, 8, 52);
  const collar = new THREE.TorusGeometry(1.83, 0.027, 6, 52);
  return gates.map((point) => {
    const hoop = new THREE.Group();
    const material = new THREE.MeshBasicMaterial({ color: amber });
    const rail = new THREE.Mesh(frame, material);
    const outer = new THREE.Mesh(collar, new THREE.MeshBasicMaterial({ color: 0x577f90 }));
    hoop.add(rail, outer);
    place(hoop, point);
    scene.add(hoop);
    const tether = new THREE.Line(
      new THREE.BufferGeometry().setFromPoints([
        new THREE.Vector3(hoop.position.x, hoop.position.y - 1.85, hoop.position.z),
        new THREE.Vector3(hoop.position.x, 1, hoop.position.z),
      ]),
      new THREE.LineDashedMaterial({ color: 0x607b87, dashSize: 0.2, gapSize: 0.38 }),
    );
    tether.computeLineDistances();
    scene.add(tether);
    return material;
  });
}

const hull = new THREE.BoxGeometry(0.78, 0.34, 0.92);
const cockpit = new THREE.BoxGeometry(0.53, 0.21, 0.6);
const arm = new THREE.BoxGeometry(2.05, 0.102, 0.16);
const duct = new THREE.TorusGeometry(0.37, 0.063, 8, 24);
const prop = new THREE.BoxGeometry(0.59, 0.024, 0.085);
const hub = new THREE.CylinderGeometry(0.075, 0.075, 0.09, 10);
const chassis = new THREE.MeshStandardMaterial({ color: 0x29404a, metalness: 0.48, roughness: 0.48 });
const canopy = new THREE.MeshStandardMaterial({ color: 0x111d25, metalness: 0.42, roughness: 0.24 });
const localPaint = new THREE.MeshStandardMaterial({ color: amber, emissive: 0x5d2d0b, roughness: 0.46 });
const remotePaint = new THREE.MeshStandardMaterial({ color: cyan, emissive: 0x0b414b, roughness: 0.46 });

function makeDrone(own: boolean): Drone {
  const object = new THREE.Group();
  const paint = own ? localPaint : remotePaint;
  const top = new THREE.Mesh(cockpit, canopy);
  top.position.set(0, 0.19, -0.07);
  const cross = new THREE.Mesh(arm, chassis);
  cross.rotation.y = Math.PI / 4;
  const otherArm = cross.clone();
  otherArm.rotation.y = -Math.PI / 4;
  object.add(new THREE.Mesh(hull, paint), top, cross, otherArm);

  const blades: THREE.Group[] = [];
  for (const x of [-0.75, 0.75]) {
    for (const y of [-0.75, 0.75]) {
      const ring = new THREE.Mesh(duct, paint);
      ring.rotation.x = Math.PI / 2;
      ring.position.set(x, 0.08, y);
      const rotor = new THREE.Group();
      rotor.position.copy(ring.position);
      rotor.add(new THREE.Mesh(prop, canopy), new THREE.Mesh(hub, paint));
      const secondBlade = new THREE.Mesh(prop, canopy);
      secondBlade.rotation.y = Math.PI / 2;
      rotor.add(secondBlade);
      blades.push(rotor);
      object.add(ring, rotor);
    }
  }
  return { object, blades };
}

export function createRange(host: HTMLElement) {
  const renderer = new THREE.WebGLRenderer({ antialias: true, alpha: true });
  renderer.setPixelRatio(Math.min(window.devicePixelRatio, 2));
  renderer.domElement.setAttribute('aria-hidden', 'true');
  host.append(renderer.domElement);

  const scene = new THREE.Scene();
  scene.fog = new THREE.FogExp2(0x1c2c36, 0.014);
  scene.add(new THREE.HemisphereLight(0xd4f2fb, 0x4c3937, 2.0));
  const sun = new THREE.DirectionalLight(0xffe1bd, 2.7);
  sun.position.set(-25, 55, 28);
  scene.add(sun);
  addRange(scene);
  const rings = addGates(scene);

  const camera = new THREE.PerspectiveCamera(52, 1, 0.2, 150);
  const look = new THREE.Vector3();
  const eye = new THREE.Vector3();
  let hasCamera = false;
  const drones = new Map<number, Drone>();
  let activeGate = -1;
  const observer = new ResizeObserver(() => {
    const { clientWidth: width, clientHeight: height } = host;
    if (!width || !height) return;
    renderer.setSize(width, height, false);
    camera.aspect = width / height;
    camera.updateProjectionMatrix();
  });
  observer.observe(host);

  function draw(pilots: Pilot[], own: Axes | undefined, dt: number, gate: number) {
    const visible = new Set<number>();
    for (const pilot of pilots) {
      visible.add(pilot.id);
      let drone = drones.get(pilot.id);
      if (!drone) {
        drone = makeDrone(pilot.own);
        drones.set(pilot.id, drone);
        scene.add(drone.object);
      }
      place(drone.object, pilot.position);
      drone.blades.forEach((rotor, i) => { rotor.rotation.y += dt * (i % 2 ? -0.025 : 0.025); });
    }
    for (const [id, drone] of drones) {
      if (visible.has(id)) continue;
      scene.remove(drone.object);
      drones.delete(id);
    }
    if (activeGate !== gate) {
      activeGate = gate;
      rings.forEach((ring, i) => ring.color.setHex(i === gate ? amber : i < gate ? cyan : 0x557989));
    }

    const [x, y, z] = own ?? start;
    const narrow = camera.aspect < 1;
    eye.set(x + (narrow ? 3 : 9), z + 8, y + (narrow ? 17 : 14));
    camera.position.lerp(eye, !hasCamera ? 1 : 1 - Math.exp(-dt / 95));
    hasCamera = true;
    look.set(x, z + 3.7, y - 4.5);
    camera.lookAt(look);
    renderer.render(scene, camera);
  }

  return { draw };
}
