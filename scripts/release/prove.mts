#!/usr/bin/env node
// scripts/release/prove.mts: prove one release in VMs, two at a time, with one command. It publishes nothing and touches no real Mac.
//
//   node scripts/release/prove.mts --version X.Y.Z --public PKG --later PKG --later PKG --old-image NAME --mes-old V --mes-new V
//        [--clean-image NAME] [--dist DIR] [--lab DIR] [--steps a,b] [--vms 1|2] [--dry-run]
//
//   --version      the release: dist/release-X.Y.Z/ from `release.mts prepare`, or --dist when that is in another checkout
//   --public       the package that customers' Macs run now
//   --later        two later lab packages, signed and never published, the lower version first
//   --old-image    a VM image with a BoldOS older than --public, and Mes; --mes-old is the Mes that it
//                  gets from its own BoldOS, --mes-new the one that --public, the release and both --later bring
//   --clean-image  a VM image with no BoldOS, and with the lab folder (answers.json, pass, the feed server) in the admin's home.
//                  Without it the step "new" does not run, and the result is not PROVED
//   --steps        only these, and what they need. The result is then not PROVED until every step has passed for this package
//
//   --vms          how many VMs at once: 2, or 1 when another session needs a place
//
// What each step does: scripts/release/prove/prove-vm.sh. The feeds are signed here, one after the other, public first: a Mac refuses a
// feed that is older than the last one it took. They name https://localhost:8443, so they are of use only inside the lab VMs.
// Result: <git-common-dir>/proof/<sha256 of the package>.json. A step that passed for the same packages, images and
// scripts does not run again. Logs: <lab>/prove-<version>/<step>.log. Exit 0 PROVED, 1 not, 64 usage.
// A step waits for its place: at most two VMs on this Mac (Apple's limit), 50% memory free, load below 30, 95 GB disk
// free, and no gate that runs. A failed VM stays, stopped: delete it after the look (tart delete pv-<step>), images can hold keys.
// Environment: BOLD_TEAM_ID, and BOLD_SIGN_P12 or BOLD_SIGN_APP, as for sign-feed.
import { spawn, spawnSync, execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { cpSync, createWriteStream, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync, statfsSync, writeFileSync } from 'node:fs';
import { homedir, loadavg, tmpdir } from 'node:os';
import { basename, join, resolve } from 'node:path';
import { parseArgs } from 'node:util';
import { higher } from './rings.mts';

export type Step = { name: string; needs?: string };
// The order is the priority when a place is free: the images first, then the longest.
export const STEPS: Step[] = [
  { name: 'base' },
  { name: 'base-mes' },
  { name: 'update', needs: 'base' },
  { name: 'rollback', needs: 'base' },
  { name: 'cut-switch', needs: 'base' },
  { name: 'new' },
  { name: 'cut-soak', needs: 'base' },
  { name: 'cut-mes-stop', needs: 'base-mes' },
  { name: 'cut-mes-start', needs: 'base-mes' },
];
export type Outcome = { ok: boolean; seconds: number; why?: string };
export type Entry = Outcome & { at: string; inputs: string };

// A pass counts only for the inputs that this step had.
export const counts = (e: Entry | undefined, inputs: string): boolean => e?.ok === true && e.inputs === inputs;

// Which steps to run: the wanted ones that have not passed, and an image step again when a step needs its image and it is gone.
export function plan(wanted: string[], passed: (s: string) => boolean, hasImage: (s: string) => boolean): Step[] {
  const run = new Set(wanted.filter((s) => !passed(s)));
  for (const s of STEPS) if (run.has(s.name) && s.needs && !(passed(s.needs) && hasImage(s.needs))) run.add(s.needs);
  return STEPS.filter((s) => run.has(s.name));
}

// Run the steps, at most `max` at once, each after the one it needs. A failure stops only the steps that need it: one run then shows
// every fault. `free(running)` says whether this Mac has a place for one more VM now.
export async function runSteps(
  steps: Step[],
  o: { max: number; free: (running: string[]) => boolean; run: (s: string) => Promise<Outcome>; done?: (s: string, r: Outcome) => void; pollMs: number },
): Promise<Map<string, Outcome>> {
  const out = new Map<string, Outcome>();
  const running = new Map<string, Promise<void>>();
  const planned = new Set(steps.map((s) => s.name));
  let left = [...steps];
  const end = (name: string, r: Outcome): void => {
    out.set(name, r);
    running.delete(name);
    o.done?.(name, r);
  };
  while (left.length || running.size) {
    for (const s of left) {
      const need = s.needs && planned.has(s.needs) ? out.get(s.needs) : { ok: true };
      if (need && !need.ok) {
        left = left.filter((x) => x !== s);
        end(s.name, { ok: false, seconds: 0, why: `not run: ${s.needs} failed` });
      } else if (need && running.size < o.max && o.free([...running.keys()])) {
        left = left.filter((x) => x !== s);
        running.set(s.name, o.run(s.name).catch((e) => ({ ok: false, seconds: 0, why: String(e) })).then((r) => end(s.name, r)));
      }
    }
    await Promise.race([...running.values(), new Promise((r) => setTimeout(r, o.pollMs))]);
  }
  return out;
}

export function feedJson(version: string, pkg: Buffer): string {
  return JSON.stringify({
    format: 'boldos.feed/1', channel: 'stable', generated_at: 1, expires_at: 2,
    releases: [{ version, url: `https://localhost:8443/BoldOS-${version}.pkg`, sha256: createHash('sha256').update(pkg).digest('hex'), size: pkg.length, published: new Date().toISOString() }],
  });
}
export const versionOf = (pkg: string): string => {
  const m = basename(pkg).match(/^BoldOS-(\d+\.\d+\.\d+)\.pkg$/);
  if (!m) throw new Error(`${pkg} is not a BoldOS-<version>.pkg`);
  return m[1];
};
// public < version < later 1 < later 2, or a Mac does not take them in this order.
export function checkOrder(versions: string[]): void {
  versions.slice(1).forEach((v, i) => {
    if (!higher(v, versions[i])) throw new Error(`${v} must be higher than ${versions[i]}`);
  });
}

// The steps wait for one Mes from --public on. A release that brings another one would fail late, for a reason that is not its fault.
export function checkPins(pins: Record<string, string>, mesNew: string): void {
  for (const [v, pin] of Object.entries(pins)) if (pin !== mesNew) throw new Error(`BoldOS ${v} brings Mes ${pin}, not ${mesNew}: prove cannot follow a Mes that changes with the release yet`);
}
function mesPin(pkg: string, version: string): string {
  const d = mkdtempSync(join(tmpdir(), 'prove-pin-'));
  try {
    execFileSync('/usr/sbin/pkgutil', ['--expand-full', pkg, join(d, 'x')], { stdio: 'ignore' });
    return String(JSON.parse(readFileSync(join(d, 'x/boldos-component.pkg/Payload/Library/BoldOS/releases', version, 'catalog/components.json'), 'utf8')).components.mes.version);
  } finally {
    rmSync(d, { recursive: true, force: true });
  }
}

const sha = (b: Buffer | string): string => createHash('sha256').update(b).digest('hex');
const say = (m: string): void => console.log(`prove: ${new Date().toTimeString().slice(0, 8)} ${m}`);

// Why this Mac has no place for one more VM now, or ''. Our own steps count even while their VM restarts.
function busy(lab: string, running: string[]): string {
  const ps = execFileSync('ps', ['-Axo', 'command'], { encoding: 'utf8' }).split('\n');
  const others = ps.filter((l) => /^\S*\/tart run /.test(l) && !running.some((s) => l.includes(`pv-${s}`))).length;
  if (others + running.length >= 2) return `${others} other VM(s) run`;
  if (ps.some((l) => /^(\/bin\/)?(sh|bash) (\S*\/)?ci\.sh$/.test(l) || /verify-all\.mjs/.test(l) && /^\S*node /.test(l) && !/bin\/worker|run\.mts/.test(l))) return 'a gate runs';
  const mem = Number(spawnSync('memory_pressure', { encoding: 'utf8' }).stdout?.match(/free percentage: (\d+)%/)?.[1] ?? 0);
  if (mem < 50) return `${mem}% memory free`;
  if (loadavg()[0] >= 30) return `the load is ${Math.round(loadavg()[0])}`;
  const fs = statfsSync(lab);
  const gb = Math.floor((fs.bavail * fs.bsize) / 2 ** 30);
  return gb < 95 ? `${gb} GB disk free` : '';
}

// End the VMs of our steps (one, or all) that still run in this lab, for a step that could not do it itself (kill -9). Only pv-<step>.
export function sweep(lab: string, steps = STEPS.map((s) => s.name)): string[] {
  const tart = `${join(lab, 'tart.app/Contents/MacOS/tart')} run `;
  const left: string[] = [];
  for (const l of execFileSync('ps', ['-Axww', '-o', 'pid=,command='], { encoding: 'utf8' }).split('\n')) {
    const name = steps.find((s) => l.includes(tart) && l.trimEnd().endsWith(` pv-${s}`));
    if (!name) continue;
    try { process.kill(Number(l.trim().split(' ')[0]), 'SIGKILL'); left.push(name); } catch { /* it ended by itself */ }
  }
  return left;
}

const children = new Set<ReturnType<typeof spawn>>();
// End every step and wait for it: a step stops its VM as it ends. Each step is a process group, so what it waits for ends too.
let stopping = false; // no step starts any more
async function stopAll(): Promise<void> {
  stopping = true;
  await Promise.all([...children].map((c) => new Promise<void>((r) => {
    c.on('close', () => r());
    try { process.kill(-(c.pid as number), 'SIGTERM'); } catch { r(); }
  })));
}

async function main(): Promise<number> {
  const { values: a } = parseArgs({
    options: {
      version: { type: 'string' }, public: { type: 'string' }, later: { type: 'string', multiple: true },
      'old-image': { type: 'string' }, 'clean-image': { type: 'string' }, 'mes-old': { type: 'string' }, 'mes-new': { type: 'string' },
      lab: { type: 'string', default: join(homedir(), 'boldos-lab-092') }, dist: { type: 'string' }, steps: { type: 'string' }, vms: { type: 'string', default: '2' }, 'dry-run': { type: 'boolean', default: false },
    },
  });
  if (!a.version || !a.public || a.later?.length !== 2 || !a['old-image'] || !a['mes-old'] || !a['mes-new']) {
    console.error('usage: prove.mts --version X.Y.Z --public PKG --later PKG --later PKG --old-image NAME --mes-old V --mes-new V [--clean-image NAME] [--dist DIR] [--lab DIR] [--steps a,b] [--vms 1|2] [--dry-run]');
    return 64;
  }
  if (a.vms !== '1' && a.vms !== '2') throw new Error('--vms is 1 or 2');
  const root = resolve(new URL('../..', import.meta.url).pathname);
  const lab = resolve(a.lab as string);
  const V = a.version;
  const dist = resolve(a.dist ?? join(root, `dist/release-${V}`));
  const pkgs = [resolve(a.public), join(dist, `releases/BoldOS-${V}.pkg`), ...a.later.map((p) => resolve(p))];
  const [PUBLIC, , LATER1, LATER2] = pkgs.map(versionOf);
  checkOrder([PUBLIC, V, LATER1, LATER2]);
  const go = JSON.parse(readFileSync(join(dist, 'go.json'), 'utf8'));
  const bytes = pkgs.map((p) => readFileSync(p));
  if (go.verdict !== 'GO' || sha(bytes[1]) !== go.sha256) throw new Error('the package in dist is not the one that got the GO');
  checkPins(Object.fromEntries(pkgs.map((p) => [versionOf(p), mesPin(p, versionOf(p))])), a['mes-new']);
  const image = (n: string): boolean => existsSync(join(lab, 'tart-home/vms', n));
  for (const n of [a['old-image'], a['clean-image']]) if (n && !image(n)) throw new Error(`no VM image ${n} in ${lab}`);

  // A pass counts only for the same packages, images, Mes versions and scripts.
  const here = join(root, 'scripts/release/prove');
  const scripts = readdirSync(here).sort().map((f) => sha(readFileSync(join(here, f)))); // once: an edit during the run is not what ran
  const inputs = (s: string): string => sha([...bytes.map(sha), s === 'new' ? a['clean-image'] ?? '' : a['old-image'], a['mes-old'], a['mes-new'], ...scripts].join());
  const common = resolve(root, execFileSync('git', ['rev-parse', '--git-common-dir'], { cwd: root, encoding: 'utf8' }).trim());
  const file = join(common, 'proof', `${go.sha256}.json`);
  let record: { version: string; commit: string; tree: string; sha256: string; steps: Record<string, Entry> } =
    { version: V, commit: go.commit, tree: go.tree, sha256: go.sha256, steps: {} };
  if (existsSync(file)) record = JSON.parse(readFileSync(file, 'utf8'));
  const passed = (s: string): boolean => counts(record.steps[s], inputs(s));

  const names = STEPS.map((s) => s.name);
  const wanted = (a.steps?.split(',') ?? names).filter((s) => s !== 'new' || a['clean-image']);
  for (const s of wanted) if (!names.includes(s)) throw new Error(`no step ${s}; the steps are ${names.join(', ')}`);
  const steps = plan(wanted, passed, (s) => image(`pv-${s}`));
  console.log(`prove: BoldOS ${V} (${go.sha256.slice(0, 12)}); public ${PUBLIC}, later ${LATER1} and ${LATER2}; Mes ${a['mes-old']} -> ${a['mes-new']}`);
  for (const s of names) console.log(`  ${s.padEnd(14)}${steps.some((x) => x.name === s) ? 'to run' : passed(s) ? 'passed before' : s === 'new' && !a['clean-image'] ? 'NOT RUN: no --clean-image' : 'not asked for'}`);
  if (a['dry-run']) {
    console.log(`prove: dry run, nothing was signed or started. This Mac now: ${busy(lab, []) || 'has a place'}`);
    return 0;
  }

  const lock = join(lab, 'prove.lock');
  try {
    mkdirSync(lock);
  } catch {
    throw new Error(`another prove uses ${lab} (${lock}): if none runs, remove that folder`);
  }
  const stop = (): void => {
    say('stops, and waits until every VM is off');
    stopAll().then(() => process.exit(130));
  };
  process.once('SIGINT', stop).once('SIGTERM', stop).once('SIGHUP', stop);
  process.on('exit', () => rmSync(lock, { recursive: true, force: true }));

  // We hold the lock, so a pv- VM that runs now is left from a prove that was killed.
  const old = sweep(lab);
  if (old.length) say(`ended VMs of an earlier run: ${old.join(', ')}`);

  const run = join(lab, `prove-${V}`);
  // Sign these versions' feeds in this order.
  const signFeeds = async (folder: string, versions: string[]): Promise<void> => {
    let last = 0;
    for (const v of versions) {
      const i = [PUBLIC, V, LATER1, LATER2].indexOf(v);
      const d = join(run, folder, v);
      rmSync(d, { recursive: true, force: true });
      mkdirSync(d, { recursive: true });
      cpSync(pkgs[i], join(d, `BoldOS-${v}.pkg`));
      writeFileSync(join(d, 'feed.json'), feedJson(v, bytes[i]));
      const s = spawnSync('sh', ['scripts/release/sign-feed', join(d, 'feed.json'), '--days', '3'], { cwd: root, encoding: 'utf8', env: { CARGO_TARGET_DIR: 'target/release-build', ...process.env } });
      if (s.status !== 0) throw new Error(`sign-feed refused ${v}: ${(s.stderr || s.stdout).trim().split('\n').pop()}`);
      const at = Number(JSON.parse(readFileSync(join(d, 'feed.json'), 'utf8')).generated_at);
      if (at <= last) throw new Error(`the feed of ${v} is not newer than the one before it`);
      last = at;
      await new Promise((r) => setTimeout(r, 1100)); // the feed's time is in whole seconds
    }
    say(`lab feeds signed in order: ${versions.join(', ')}`);
  };
  if (steps.some((s) => s.name !== 'new')) await signFeeds('feeds', [PUBLIC, V, LATER1, LATER2]);

  const env = {
    ...process.env, LAB: lab, RUN: run, PUBLIC, V, LATER1, LATER2, OLD: a['old-image'], CLEAN: a['clean-image'] ?? '', MES_OLD: a['mes-old'], MES_NEW: a['mes-new'],
  };
  let waited = '';
  await runSteps(steps, {
    max: Number(a.vms),
    pollMs: 15_000,
    free: (running) => {
      if (stopping) return false;
      const why = busy(lab, running);
      if (why && why !== waited) say(`waits for a place: ${why}`);
      waited = why;
      return !why;
    },
    run: async (s) => {
      // A new Mac first reads the real stable feed. Its lab feeds are signed just before, so that they are newer than that one.
      if (s === 'new') await signFeeds('feeds-new', [V, LATER1]);
      if (stopping) return { ok: false, seconds: 0, why: 'stopped' };
      return new Promise((res) => {
        const t0 = Date.now();
        const log = join(run, `${s}.log`);
        const out = createWriteStream(log);
        const c = spawn('bash', [join(here, 'prove-vm.sh'), s], { env: { ...env, FEEDS: join(run, s === 'new' ? 'feeds-new' : 'feeds') }, detached: true, stdio: ['ignore', 'pipe', 'pipe'] });
        children.add(c);
        c.stdout.pipe(out, { end: false });
        c.stderr.pipe(out, { end: false });
        say(`${s} started (${log})`);
        c.on('error', (e) => res({ ok: false, seconds: 0, why: String(e) }));
        c.on('close', (code) => {
          children.delete(c);
          if (sweep(lab, [s]).length) say(`${s} left its VM running: ended`);
          out.end(() => {
            const tail = readFileSync(log, 'utf8').trim().split('\n').pop() ?? '';
            res({ ok: code === 0 && tail.endsWith(`PROVED ${s}`), seconds: Math.round((Date.now() - t0) / 1000), ...(code === 0 ? {} : { why: tail }) });
          });
        });
      });
    },
    done: (s, r) => {
      say(`${s} ${r.ok ? 'passed' : `FAILED: ${r.why}`} after ${r.seconds}s`);
      record.steps[s] = { ...r, at: new Date().toISOString(), inputs: inputs(s) };
      mkdirSync(join(common, 'proof'), { recursive: true });
      writeFileSync(`${file}.tmp`, JSON.stringify(record, null, 1) + '\n');
      renameSync(`${file}.tmp`, file);
      // A failed VM stays, stopped, for a look. The next run of the step deletes it.
      if (r.ok && !s.startsWith('base')) deleteVm(s);
    },
  });
  function deleteVm(s: string): void {
    spawnSync(join(lab, 'tart.app/Contents/MacOS/tart'), ['delete', `pv-${s}`], { env: { ...process.env, TART_HOME: join(lab, 'tart-home') } });
  }

  const missing = names.filter((s) => !passed(s));
  if (!missing.length) for (const s of ['base', 'base-mes']) if (image(`pv-${s}`)) deleteVm(s);
  console.log(`prove: ${missing.length ? `NOT PROVED: ${missing.join(', ')}` : 'PROVED'}; ${file}`);
  return missing.length ? 1 : 0;
}

if (import.meta.main) {
  main().then(
    (c) => process.exit(c),
    async (e) => {
      console.error(`prove: ${e instanceof Error ? e.message : e}`);
      await stopAll();
      process.exit(1);
    },
  );
}
