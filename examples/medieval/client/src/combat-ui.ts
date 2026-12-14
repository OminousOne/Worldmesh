import type { GameEvent, WorldmeshClient } from '@worldmesh/client';
import type { DebugPanel, TraceNote } from '@worldmesh/debug';
import { nameOf, type Ability, type BotMode, type Commands, type Components, type Events, type Happening, type Move, type MoveState, type Target, type Welcome } from './game.ts';

type Client = WorldmeshClient<Components, Events, Welcome, Move, Commands, MoveState>;

/** The server enforces these ranges and cooldowns. The client uses them for aiming. */
export const ABILITIES = {
  sword: { range: 1.5, cooldownMs: 800, radius: 0 },
  bow: { range: 12, cooldownMs: 1200, radius: 0 },
  fireball: { range: 10, cooldownMs: 3000, radius: 2.5 },
} satisfies Record<Ability, { range: number; cooldownMs: number; radius: number }>;

export function abilitySender(client: Client, dead: () => boolean) {
  const readyAt = { sword: 0, bow: 0, fireball: 0 };
  return (ability: Ability, target: Target) => {
    if (dead() || performance.now() < readyAt[ability]) return false;
    readyAt[ability] = performance.now() + ABILITIES[ability].cooldownMs + 60;
    client.sendCommand('use', { ability, target });
    return true;
  };
}

export function combatTrace(event: GameEvent): TraceNote | undefined {
  const ev = { k: event.name, ...(event.data as object) } as Happening;
  if (ev.k === 'used') {
    const aim = 'entity' in ev.target ? ` → ${nameOf(ev.target.entity, false)}` : '';
    return { trace: ev.trace, start: { label: `${nameOf(ev.actor, false)} ${ev.ability}${aim}`, group: ev.group, area: !('entity' in ev.target) } };
  }
  if (ev.k !== 'effect') return;
  const landed = ev.outcome === 'hit' || ev.outcome === 'killed';
  const names = { hit: `hit ${ev.damage}`, killed: 'killed', out_of_range: 'out of range', blocked: 'blocked' };
  return { trace: ev.trace, result: { text: names[ev.outcome], landed } };
}

export function combatUI(client: Client, panel: DebugPanel, drawEvent: (event: Happening) => void) {
  const logEl = document.createElement('div');
  logEl.className = 'combat-log';
  document.body.append(logEl);
  const logTimes = new WeakMap<Element, number>();
  setInterval(() => {
    const now = performance.now();
    for (const line of [...logEl.children]) {
      const age = now - (logTimes.get(line) ?? now);
      if (age > 6000) line.remove();
      else if (age > 5000) line.classList.add('fade');
    }
  }, 250);
  let othersLogged = { second: 0, count: 0 };
  const log = (text: string, mine = true) => {
    if (!mine) {
      const second = Math.floor(performance.now() / 1000);
      if (othersLogged.second !== second) othersLogged = { second, count: 0 };
      if (++othersLogged.count > 3) return;
    }
    const line = document.createElement('div');
    line.textContent = text;
    logTimes.set(line, performance.now());
    logEl.prepend(line);
    while (logEl.children.length > 7) logEl.lastElementChild!.remove();
  };

  const hitBuckets: [number, number, number, number, number][] = [];
  const outcomes = { hit: 'hit', killed: 'killed', out_of_range: 'missed (out of reach)', blocked: 'missed (a wall in the way)' };
  client.on('used', (used) => drawEvent({ k: 'used', ...used }));
  client.on('effect', (ev) => {
    drawEvent({ k: 'effect', ...ev });
    const cross = ev.from_group !== ev.to_group;
    const second = Math.floor(performance.now() / 1000);
    let bucket = hitBuckets[hitBuckets.length - 1];
    if (!bucket || bucket[0] !== second) hitBuckets.push((bucket = [second, 0, 0, 0, 0]));
    if (cross) {
      bucket[2]++;
      bucket[4] += ev.delay_ticks;
    } else bucket[1]++;
    if (ev.forwarded) bucket[3]++;
    const mine = ev.actor === client.me || ev.target === client.me;
    if (!cross && !mine) return;
    const where = cross
      ? ` · ${panel.short(ev.from_group)} → ${panel.short(ev.to_group)}${ev.forwarded ? ' (forwarded after a handoff)' : ''}`
      : ` · within ${panel.short(ev.to_group)}`;
    const amount = ev.damage ? ` ${ev.damage}` : '';
    log(`${nameOf(ev.actor, false)} ${outcomes[ev.outcome]} ${nameOf(ev.target, false)} (${ev.ability}${amount})${where}`, mine);
  });
  client.on('trade_finished', ({ buyer, seller, committed }) => {
    if (!committed) log(`${nameOf(buyer, false)} and ${nameOf(seller, false)} could not complete the trade.`);
  });

  const bots = panel.addSection('Combat and bots');
  bots.innerHTML =
    `<div class="row"><input type="number" class="bots-count" aria-label="Bot count" value="20" min="1" max="200" /> bots ` +
    `<button class="wide bots-spawn">Spawn</button><button class="wide bots-clear">Clear</button></div>` +
    `<div class="row">New bots <select class="bots-mode" aria-label="New bot behavior" title="How the next bots you spawn behave">` +
    `<option value="aggressive" selected>pick fights</option><option value="fight_back">only fight back</option>` +
    `<option value="wander">just run around</option></select></div>` +
    `<div class="row"><button class="wide bots-trade">Trade between two visible bots</button></div>` +
    `<div class="muted combat-stats"></div>`;
  const q = <T extends HTMLElement>(cls: string) => bots.querySelector<T>(`.${cls}`)!;
  q('bots-spawn').addEventListener('click', (e) => {
    const count = Math.max(1, Math.min(200, Math.round(Number(q<HTMLInputElement>('bots-count').value)) || 20));
    client.sendCommand('spawn_bots', { count, mode: q<HTMLSelectElement>('bots-mode').value as BotMode });
    (e.currentTarget as HTMLElement).blur();
  });
  q('bots-clear').addEventListener('click', (e) => {
    client.sendCommand('clear_bots', null);
    (e.currentTarget as HTMLElement).blur();
  });
  q('bots-trade').addEventListener('click', (e) => {
    const [buyer, seller] = [...client.entities.values()].filter(({ state }) => state.view.purse);
    if (buyer && seller) client.sendCommand('trade_bots', { buyer: buyer.state.id, seller: seller.state.id });
    else log('Two bots need to be in view to trade.');
    (e.currentTarget as HTMLElement).blur();
  });

  const combatStats = q('combat-stats');
  combatStats.style.marginTop = '4px';
  combatStats.style.maxWidth = '230px';
  const purses = new Map<number, NonNullable<Components['purse']>>();
  client.listen({
    removed: (id) => purses.delete(id),
    snapshot: ({ entities }) => {
      for (const { id, view } of entities) {
        if (!view.purse) continue;
        const previous = purses.get(id);
        const { coins, apples } = view.purse;
        if (previous && (coins !== previous.coins || apples !== previous.apples)) {
          log(`${nameOf(id, true)} now has ${coins} coins and ${apples} apples.`);
        }
        purses.set(id, view.purse);
      }
      const since = Math.floor(performance.now() / 1000) - 9;
      while (hitBuckets.length && hitBuckets[0][0] < since) hitBuckets.shift();
      let within = 0, across = 0, forwarded = 0, delay = 0;
      for (const [, w, c, f, d] of hitBuckets) {
        within += w;
        across += c;
        forwarded += f;
        delay += d;
      }
      const text = `last 10 s: ${within} hits within one group, ${across} across groups ` +
        `(all land +${across ? (delay / across).toFixed(1) : '1'} tick later), ${forwarded} forwarded after a handoff`;
      if (combatStats.textContent !== text) combatStats.textContent = text;
    },
  });
  return log;
}
