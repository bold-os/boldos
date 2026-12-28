// tests/release-prove.test.mts: the VM proofs of a release (scripts/release/prove.mts and prove/prove-vm.sh) against a stand-in for tart.
// Run by scripts/ci.sh (misc lane). The stand-in plays a Mac that takes an offer, soaks, commits or rolls back, a few state reads each.
// So this tests the scripts' own logic: which step passes, which fails, the order and the two places. It proves nothing about BoldOS.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { STEPS, checkOrder, checkPins, counts, feedJson, plan, runSteps, sweep, versionOf, type Outcome } from '../scripts/release/prove.mts';

const TART = `#!/usr/bin/env node
const fs = require('fs'), path = require('path');
const [verb, ...a] = process.argv.slice(2), dir = path.join(process.env.TART_HOME, 'vms');
const file = (vm) => path.join(dir, vm, 'mac.json');
const fault = process.env.FAKE_FAULT || '';
if (verb === 'clone') { if (!fs.existsSync(path.join(dir, a[0]))) process.exit(1); fs.cpSync(path.join(dir, a[0]), path.join(dir, a[1]), { recursive: true }); process.exit(0); }
if (verb === 'delete') { fs.rmSync(path.join(dir, a[0]), { recursive: true, force: true }); process.exit(0); }
if (verb === 'run') {
  const vm = a[a.length - 1], m = JSON.parse(fs.readFileSync(file(vm))); m.pid = process.pid; m.off = false;
  // After a cut in the switch the Mac goes back; after a cut in the soak it goes on.
  if (m.phase === 'switch') { m.phase = ''; m.state = 'rolled-back'; m.last = 'rolled-back'; m.bad.push(m.to); m.cur = m.installed; }
  // A Mac that stopped while its Mes upgrade was open goes back to the Mes before.
  if (m.open > 0) { m.mes = m.mes === '3' ? '2' : '1'; m.open = 0; m.up = false; }
  if (fault === 'mes-back') { m.mes = '2'; m.up = false; }
  if (fault === 'mes-lost' && m.booted) m.mesUp = false;
  m.booted = true;
  fs.writeFileSync(file(vm), JSON.stringify(m));
  // Its folder is gone: the test was killed. A half-written file is only read again.
  setInterval(() => { try { if (JSON.parse(fs.readFileSync(file(vm))).off) process.exit(0); } catch { if (!fs.existsSync(dir)) process.exit(0); } }, 20);
} else if (verb === 'exec') {
  const vm = a[1], cmd = a[4]; let m;
  try { m = JSON.parse(fs.readFileSync(file(vm))); process.kill(m.pid, 0); } catch { process.exit(1); }
  const save = () => { fs.writeFileSync(file(vm) + process.pid, JSON.stringify(m)); fs.renameSync(file(vm) + process.pid, file(vm)); };
  const has = (s) => cmd.includes(s);
  const newer = (x, y) => x.localeCompare(y, 'en', { numeric: true }) > 0;
  if (has('cat > lab/www/feed.json.tmp')) { m.feed = JSON.parse(fs.readFileSync(0)).releases[0].version; m.n = 0; save(); }
  else if (has('cat > lab/')) { fs.readFileSync(0); }
  else if (has('sh lab/on.sh')) { m.auto = true; m.up = has('tier1'); if (m.up && m.mes === '1') { m.mes = '2'; m.open = 1; } save(); }
  else if (has('prefs --json')) console.log('{"id":"update.auto","value":"' + (m.auto ? 'apply' : 'off') + '"}');
  else if (has('boldos verify')) {
    if (fault === 'verify-down' && m.installed === process.env.V) console.log('NOT OK verify');
    else { console.log('NOT OK verify\\n  ok   disk/free want=1 got=1\\n  RED  boot/power-autorestart want=1 got=2'); if (fault === 'red' && m.installed === process.env.V) console.log('  RED  apps/row want=running got=stopped'); if (fault === 'waits' && m.installed === process.env.V) console.log('  wait services/root.row.x want=running got=waiting'); }
  }
  else if (has('outage.py 4600')) console.log(fault === 'long-away' ? '12:00:00 hub=up HUB WAS AWAY 540.0 s' : fault === 'gone' ? '12:00:00 hub=up\\n12:00:09 hub=DOWN' : '12:00:00 hub=up HUB WAS AWAY 2.5 s');
  else if (has('bootsessionuuid')) console.log(m.boots);
  else if (has('shutdown -r')) { if (fault !== 'no-reboot') m.boots++; save(); }
  else if (has('boldos setup')) { m.setup = fault !== 'setup-half'; save(); if (fault === 'setup-fails') process.exit(3); }
  else if (has('extract state raw')) console.log(m.setup ? 'ready' : 'needs_decisions');
  else if (has('lab/closed.sh')) { if (fault === 'stays-open') process.exit(1); if (fault === 'closes-back') { m.mes = '2'; m.up = false; } m.open = 0; save(); console.log('closed'); }
  else if (has('freeze.pl')) console.log(fault === 'missed' ? 'MISSED' : 'FROZEN');
  else if (has('echo flipped')) { m.phase = 'switch'; m.to = m.feed; m.cur = m.feed; save(); console.log('flipped'); }
  else if (has('/bin/bold-web')) { m.broken = fault !== 'stays-bad'; save(); }
  else if (has('installer -pkg')) { m.installed = m.cur = process.env.V; m.state = 'current'; m.last = '-'; m.jobs = 5; save(); }
  else if (has('! -e /Library/BoldOS')) process.exit(m.installed ? 1 : 0);
  else if (has('shutdown -h')) { m.off = true; save(); }
  else if (has('lab/state.sh')) {
    const V = m.feed;
    if (m.auto && V && newer(V, m.installed) && !m.bad.includes(V) && m.phase !== 'switch') {
      m.n++;
      if (m.n === 2) { m.phase = 'soak'; m.state = 'soaking'; m.to = m.cur = V; }
      if (m.phase === 'soak' && m.broken) { m.phase = ''; m.broken = false; m.state = m.last = 'rolled-back'; m.bad.push(V); m.cur = m.installed; }
      else if (m.n >= 9) { m.phase = ''; m.state = 'current'; m.last = 'committed'; m.installed = V; }
    }
    if (m.up && m.mes === '2' && m.last === 'committed') { m.mes = '3'; m.open = 1; }
    save();
    console.log([m.state, m.installed, m.last, 'releases/' + m.cur, 'mes=' + m.mes, 'procs=' + (m.mesUp ? 11 : 0), 'hub=' + (m.mesUp ? 'up' : 'down'), 'jobs=5'].join(' '));
  }
}
`;
const MAC = { installed: '0.1.1', cur: '0.1.1', state: 'current', last: '-', bad: [], mes: '1', mesUp: true, n: 0, phase: '', boots: 1 };

const lives = (pid: number): boolean => { try { process.kill(pid, 0); return true; } catch { return false; } };

function lab(t: any) {
  const dir = mkdtempSync(join(tmpdir(), 'prove-'));
  // A test that fails early leaves steps behind: end them and their VMs before the folder goes.
  const live = new Set<ReturnType<typeof spawn>>();
  const keep = (c: ReturnType<typeof spawn>): void => { live.add(c); c.on('exit', () => live.delete(c)); };
  t.after(() => {
    for (const c of live) c.kill('SIGKILL');
    sweep(dir);
    rmSync(dir, { recursive: true, force: true });
  });
  const bin = join(dir, 'tart.app/Contents/MacOS');
  mkdirSync(bin, { recursive: true });
  writeFileSync(join(bin, 'tart'), TART);
  chmodSync(join(bin, 'tart'), 0o755);
  const image = (n: string, m: object): void => {
    mkdirSync(join(dir, 'tart-home/vms', n), { recursive: true });
    writeFileSync(join(dir, 'tart-home/vms', n, 'mac.json'), JSON.stringify(m));
  };
  image('old', MAC);
  image('clean', { ...MAC, installed: '', cur: '', mes: '-', mesUp: false });
  for (const v of ['0.1.2', '0.1.3', '0.1.8', '0.1.9']) {
    const f = join(dir, 'run/feeds', v);
    mkdirSync(f, { recursive: true });
    writeFileSync(join(f, `BoldOS-${v}.pkg`), v);
    writeFileSync(join(f, 'feed.json'), feedJson(v, Buffer.from(v)));
    writeFileSync(join(f, 'feed.json.sig'), 'sig');
  }
  const env = { ...process.env, LAB: dir, RUN: join(dir, 'run'), FEEDS: join(dir, 'run/feeds'), PUBLIC: '0.1.2', V: '0.1.3', LATER1: '0.1.8', LATER2: '0.1.9', OLD: 'old', CLEAN: 'clean', MES_OLD: '2', MES_NEW: '3', PROVE_TICK: '0.004' };
  const step = (s: string, fault = '') =>
    new Promise<{ code: number; last: string; out: string }>((res) => {
      const c = spawn('bash', [new URL('../scripts/release/prove/prove-vm.sh', import.meta.url).pathname, s], { env: { ...env, FAKE_FAULT: fault, PROVE_LIMIT: fault ? '0.012' : '0.05' }, stdio: ['ignore', 'pipe', 'pipe'] });
      keep(c);
      let out = '';
      c.stdout.on('data', (d) => (out += d));
      c.stderr.on('data', (d) => (out += d));
      c.on('close', (code) => res({ code: code ?? 1, out, last: out.trim().split('\n').pop() ?? '' }));
    });
  const pid = (s: string): number => JSON.parse(readFileSync(join(dir, `tart-home/vms/pv-${s}/mac.json`), 'utf8')).pid;
  const running = (s: string): boolean => {
    try { return lives(pid(s)); } catch { return false; }
  };
  // Start a step, do something to it when its VM runs, and wait until it has ended.
  const upset = (s: string, how: (c: ReturnType<typeof spawn>) => void) =>
    new Promise<number>((res) => {
      const c = spawn('bash', [new URL('../scripts/release/prove/prove-vm.sh', import.meta.url).pathname, s], { env: { ...env, FAKE_FAULT: '', PROVE_LIMIT: '0.05' }, detached: true, stdio: ['ignore', 'pipe', 'pipe'] });
      keep(c);
      c.stdout.on('data', (d) => { if (/red before/.test(String(d))) { const vm = pid(s); process.kill(vm, 0); how(c); c.on('exit', () => res(vm)); } });
    });
  return { dir, step, upset, running, image: (n: string) => existsSync(join(dir, 'tart-home/vms', n)) };
}

test('every step proves a Mac that behaves, and leaves no VM running', { timeout: 300_000 }, async (t) => {
  const l = lab(t);
  for (const names of [['base', 'base-mes'], STEPS.map((s) => s.name).filter((s) => !s.startsWith('base'))]) {
    const got = await Promise.all(names.map((s) => l.step(s)));
    got.forEach((r, i) => assert.ok(r.code === 0 && r.last.endsWith(`PROVED ${names[i]}`), `${names[i]}:\n${r.out}`));
    names.forEach((s) => assert.equal(l.running(s), false, `${s} still runs`));
  }
});

test('a Mac that misbehaves is not proved', { timeout: 300_000 }, async (t) => {
  const l = lab(t);
  assert.equal((await l.step('base')).code, 0);
  assert.equal((await l.step('base-mes')).code, 0);
  const want: [string, string, RegExp][] = [
    ['cut-soak', 'red', /FAIL: new red line: .*apps\/row/],
    ['cut-soak', 'verify-down', /FAIL: verify does not answer/],
    ['rollback', 'stays-bad', /FAIL: 0\.1\.3 did not roll back/],
    ['cut-switch', 'mes-back', /FAIL: not whole after the cut/],
    ['cut-mes-start', 'missed', /FAIL: the moment was missed/],
    ['cut-mes-stop', 'mes-lost', /FAIL: Mes did not come back/],
    ['update', 'no-reboot', /FAIL: it did not restart/],
    ['new', 'setup-half', /FAIL: BoldOS is not ready after setup/],
    ['nonsense', '', /FAIL: no step/],
  ];
  const run = async ([s, fault, why]: (typeof want)[number]): Promise<void> => {
    const r = await l.step(s, fault);
    assert.ok(r.code !== 0 && why.test(r.last), `${s} with ${fault}: exit ${r.code}\n${r.out}`);
    assert.equal(l.running(s), false, `${s} still runs`);
  };
  await Promise.all(want.slice(1).map(run));
  // The same steps as others above: they share a VM name.
  await Promise.all([want[0], ['rollback', 'long-away', /FAIL: Mes's hub was away/], ['update', 'gone', /FAIL: Mes's hub was away .*did not come back/], ['new', 'setup-fails', /FAIL: setup failed/]].map((w) => run(w as (typeof want)[number])));
  await Promise.all(([
    ['update', 'mes-back', /FAIL: 0\.1\.3 did not commit/],
    ['rollback', 'mes-back', /FAIL: 0\.1\.3 did not roll back/],
    ['cut-soak', 'mes-back', /FAIL: 0\.1\.3 did not commit after the cut/],
    ['cut-mes-start', 'stays-open', /FAIL: the Mes upgrade stays open/],
  ] as typeof want).map(run));
  await run(['cut-soak', 'waits', /FAIL: new red line: .*services\/root\.row\.x/]);
  await run(['base', 'closes-back', /FAIL: Mes did not stay 3/]);
  await run(['base', 'stays-open', /FAIL: the Mes upgrade stays open/]); // last: it replaces the image that the others start from
});

test('a step that is stopped ends its VM', { timeout: 60_000 }, async (t) => {
  const l = lab(t);
  assert.equal((await l.step('base')).code, 0);
  const gone = async (vm: number): Promise<boolean> => {
    for (let i = 0; i < 50 && lives(vm); i++) await new Promise((r) => setTimeout(r, 100));
    return !lives(vm);
  };
  const end = async (what: string, vm: number): Promise<void> => {
    const ok = await gone(vm);
    if (!ok) process.kill(vm, 'SIGKILL');
    assert.ok(ok, `${what}: the VM still runs`);
  };
  await end('stopped', await l.upset('cut-soak', (c) => process.kill(-(c.pid as number), 'SIGTERM')));
  await end('its folder is gone', await l.upset('cut-soak', (c) => { rmSync(join(l.dir, 'run/cut-soak'), { recursive: true }); c.kill('SIGTERM'); }));
  // kill -9 of the script: nothing in it can act, so prove.mts ends that VM, and no other one.
  const vm = await l.upset('cut-soak', (c) => c.kill('SIGKILL'));
  assert.ok(lives(vm));
  assert.deepEqual(sweep(l.dir, ['update']), []);
  assert.deepEqual(sweep(l.dir), ['cut-soak']);
  await end('after the sweep', vm);
  await end('nobody reads its output', await l.upset('cut-soak', (c) => { c.stdout?.destroy(); c.stderr?.destroy(); }));
});

test('steps: two at a time, after what they need, and a failure stops only what needs it', async () => {
  let now = 0;
  let most = 0;
  const order: string[] = [];
  const go = (bad: string[], free = (r: string[]) => r.length < 2) =>
    runSteps(STEPS, {
      max: 2, pollMs: 2, free,
      run: async (s): Promise<Outcome> => {
        order.push(s);
        most = Math.max(most, ++now);
        await new Promise((r) => setTimeout(r, 5));
        now--;
        if (bad.includes('throw')) throw new Error('x');
        return { ok: !bad.includes(s), seconds: 1 };
      },
    });
  const all = await go([]);
  assert.equal([...all.values()].filter((r) => r.ok).length, STEPS.length);
  assert.equal(most, 2);
  for (const s of STEPS) if (s.needs) assert.ok(order.indexOf(s.needs) < order.indexOf(s.name));
  const some = await go(['base-mes', 'rollback']);
  assert.deepEqual([...some].filter(([, r]) => !r.ok).map(([s]) => s).sort(), ['base-mes', 'cut-mes-start', 'cut-mes-stop', 'rollback']);
  assert.match(some.get('cut-mes-stop')?.why ?? '', /not run: base-mes failed/);
  // Another VM on this Mac takes one place.
  most = 0;
  await go([], (r) => r.length < 1);
  assert.equal(most, 1);
  assert.equal([...(await go(['throw'])).values()].filter((r) => r.ok).length, 0);
});

test('plan: a step that passed does not run again, and an image comes back when a step needs it', () => {
  const names = (wanted: string[], passed: string[], images: string[]): string[] =>
    plan(wanted, (s) => passed.includes(s), (s) => images.includes(s)).map((s) => s.name);
  assert.deepEqual(names(['rollback'], [], []), ['base', 'rollback']);
  assert.deepEqual(names(['rollback'], ['base'], ['base']), ['rollback']);
  assert.deepEqual(names(['rollback'], ['base'], []), ['base', 'rollback']);
  assert.deepEqual(names(['rollback'], ['base', 'rollback'], []), []);
});

test('a pass counts only for its own inputs: a clean image that comes later leaves the other passes', () => {
  const e = { ok: true, seconds: 1, at: '', inputs: 'a' };
  assert.deepEqual([counts(e, 'a'), counts(e, 'b'), counts({ ...e, ok: false }, 'a'), counts(undefined, 'a')], [true, false, false, false]);
});

test('closed.sh: only root\'s own "gone" is closed', (t) => {
  const d = mkdtempSync(join(tmpdir(), 'closed-'));
  t.after(() => rmSync(d, { recursive: true, force: true }));
  mkdirSync(join(d, 'bin'));
  const say = (sudo: string, j: string): string => {
    writeFileSync(join(d, 'bin/sudo'), `#!/bin/sh\n${sudo}\n`);
    chmodSync(join(d, 'bin/sudo'), 0o755);
    const r = spawnSync('sh', [new URL('../scripts/release/prove/closed.sh', import.meta.url).pathname, '0'], { encoding: 'utf8', env: { ...process.env, PATH: `${d}/bin:${process.env.PATH}`, J: join(d, j) } });
    return `${r.status} ${r.stdout.trim()}`;
  };
  writeFileSync(join(d, 'open.json'), '');
  assert.equal(say('shift; exec "$@"', 'gone.json'), '0 closed');
  assert.equal(say('shift; exec "$@"', 'open.json'), '1 ');
  assert.equal(say('shift; exec "$@"', 'no-folder/gone.json'), '1 ');
  assert.equal(say('exit 1', 'gone.json'), '1 ');
});

test('versions: the packages must be in the order that a Mac takes them', () => {
  checkOrder(['0.1.92', '0.1.94', '0.1.993', '0.1.994']);
  assert.throws(() => checkOrder(['0.1.92', '0.1.94', '0.1.94', '0.1.995']), /0\.1\.94 must be higher/);
  assert.throws(() => checkOrder(['0.1.92', '0.1.100', '0.1.99', '0.1.995']), /0\.1\.99 must be higher than 0\.1\.100/);
  checkPins({ '0.1.94': '1.0-461', '0.1.95': '1.0-461' }, '1.0-461');
  assert.throws(() => checkPins({ '0.1.94': '1.0-461', '0.1.95': '1.0-480' }, '1.0-461'), /0\.1\.95 brings Mes 1\.0-480/);
  assert.equal(versionOf('/x/BoldOS-0.1.94.pkg'), '0.1.94');
  assert.throws(() => versionOf('/x/BoldOS-0.1.94-signed.pkg'), /is not a/);
});
