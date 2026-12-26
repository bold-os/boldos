#!/usr/bin/env node
// scripts/release/release.mts: from "a commit is ready" to "a release is staged, checked, and either GO or NO-GO" (prepare), then
// onto the beta feed (deploy), then the same bytes onto the stable feed (promote). `stop` is the emergency way back.
//
//   node scripts/release/release.mts prepare --version X.Y.Z [--old-helperd PATH]
//   node scripts/release/release.mts deploy  --ring beta --version X.Y.Z --site DIR [--yes]
//   node scripts/release/release.mts promote --version X.Y.Z --proof FILE --site DIR [--yes]
//   node scripts/release/release.mts stop    --version OLDER --site DIR [--yes]
//
// prepare: CHANGELOG.md must have a section for the version (its text goes into the signed feed, notes.mts). Then three
// things run at once from this checkout (it must be clean; the commit is HEAD):
//   gate    a gate record for HEAD's tree (scripts/ci.sh writes one on a pass), else the narrow check when the only change since
//           the nearest gated commit is catalog/components.json (a Mes pin; CHANGELOG.md beside it does not count), else the
//           full gate (scripts/ci.sh, three lanes)
//   build   scripts/release/build-pkg (signs eight files at a time, notarizes, staples) into its own cargo target dir, so it
//           never waits on the gate's cargo lock, then scripts/release/publish-layout into dist/release-<version>/
//   verify  (after build) the pkg's sha256 and size against the feed; the feed pair with the new bold-helperd --check-feed and
//           with --old-helperd (a 0.1.67-era binary), pkgutil, stapler validate, spctl
// Both gate and verify must pass: then dist/release-<version>/go.json says GO. A failed gate stops the build. Nothing is published.
//
// deploy, promote and stop change a public feed. Without --yes they print the plan and write nothing; only the lead runs them with it.
//   deploy   needs go.json (GO), a good commit (`releaseSource`: on main, or a gated and pushed release branch) and no hold for beta
//            in scripts/release/holds.json on origin's main. The package goes to public/releases/, the feed pair to its beta/.
//   promote  the same checks for stable, and a proof that a Mac on the beta feed committed this build and then read the feed twice
//            (scripts/release/beta-proof.sh, judged by rings.mts). It signs nothing: the beta feed's bytes become the stable feed.
//   stop     signs a new feed for an OLDER release and puts it on both feeds. It reads no hold.
// Each commits in the site, runs its tools/deploy.sh, then polls the live feed + sig until `bold-helperd --check-feed` accepts the
// pair, the feed's generated_at is the right one, and the pkg's sha256 and size match.
//
// Environment: the signing variables build-pkg reads (BOLD_SIGN_P12 or BOLD_SIGN_APP, BOLD_INSTALLER_P12 or BOLD_SIGN_INSTALLER,
// BOLD_NOTARY_KEY + _KEY_ID + _ISSUER or BOLD_NOTARY_PROFILE), BOLD_TEAM_ID and BOLD_FEED_URL. This file reads no secret itself.
import { spawn, execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync, copyFileSync, createWriteStream } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, relative, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';
import { releaseNotes } from './notes.mts';
import { HOLDS_FILE, higher, holdLine, judgeHolds, judgeProof, readFeed, ringDir, ringUrl, type Feed, type Ring } from './rings.mts';

export const PIN_FILE = 'catalog/components.json';
// The release's own words. No test or build reads it but the notes check of prepare.
const NOTES_FILE = 'CHANGELOG.md';

export type GateDecision =
  | { mode: 'record'; rev: string }
  | { mode: 'pin-only'; base: string }
  | { mode: 'full' };

// Which gate does this commit need? `ancestors` is HEAD first, then its first-parent history, nearest first.
// `lookup(rev)` says whether rev's tree has a gate record; `changed(base)` lists the file names that differ from base to HEAD.
export function decideGate(o: {
  ancestors: string[];
  lookup: (rev: string) => boolean;
  changed: (base: string) => string[];
}): GateDecision {
  const [head, ...older] = o.ancestors;
  if (head === undefined) return { mode: 'full' };
  if (o.lookup(head)) return { mode: 'record', rev: head };
  for (const rev of older) {
    if (!o.lookup(rev)) continue;
    // The nearest gated commit decides: a farther one would only add more changes to the diff. A pin release
    // writes its CHANGELOG.md section too.
    const names = o.changed(rev).filter((n) => n !== NOTES_FILE);
    return names.length === 1 && names[0] === PIN_FILE ? { mode: 'pin-only', base: rev } : { mode: 'full' };
  }
  return { mode: 'full' };
}

export type ReleaseSource = { onMain: boolean; base: string; extra: string[]; problems: string[] };

// Where a release commit comes from. On origin's main: good. Else it is a release branch, and it is good only when it branched from
// main, this exact tree has its own gate record, and a branch on origin holds the commit. `extra` names every commit that is not on
// main, merged ones too: the plan prints them, so nobody releases a change that main does not have without seeing it.
// `gated(rev)` is `ci.sh --lookup rev`: a record for the tree of rev and this toolchain. The caller fetches origin first.
export function releaseSource(root: string, commit: string, tree: string, gated: (rev: string) => boolean): ReleaseSource {
  const ok = (args: string[]): boolean => {
    try {
      execFileSync('git', args, { cwd: root, stdio: 'ignore' });
      return true;
    } catch {
      return false;
    }
  };
  const main = 'refs/remotes/origin/main';
  const problems: string[] = [];
  if (sh(root, ['rev-parse', `${commit}^{tree}`]) !== tree) problems.push('go.json names another tree than the commit has');
  if (ok(['merge-base', '--is-ancestor', commit, main])) return { onMain: true, base: commit, extra: [], problems };
  const extra = sh(root, ['log', '--format=%h %s', `${main}..${commit}`]).split('\n');
  const base = ok(['merge-base', main, commit]) ? sh(root, ['merge-base', main, commit]) : '';
  if (!base) problems.push('it did not branch from main');
  if (!gated(commit)) problems.push(`no gate record for its tree ${tree.slice(0, 12)}: run scripts/ci.sh on it`);
  const heads = sh(root, ['ls-remote', '--heads', 'origin']).split('\n').map((l) => l.split('\t')[0]).filter(Boolean);
  if (!heads.some((h) => ok(['merge-base', '--is-ancestor', commit, h]))) problems.push('no branch on origin holds it: push it');
  return { onMain: false, base, extra, problems };
}
export function sourceLines(s: ReleaseSource): string[] {
  if (s.onMain) return ['  source      on main'];
  return [
    `  source      a release branch, from main at ${s.base.slice(0, 12) || '(nothing)'}; ${s.extra.length} commit(s) NOT on main:`,
    ...s.extra.map((x) => `                ${x}`),
  ];
}

export type PollResult = { ok: boolean; attempts: number; ms: number; why: string };

// Fetch the live feed pair until it passes the box's own check. A mixed pair (a new feed with the old signature, as a CDN can
// serve for a while) fails the check and is retried; so is a pair for an older feed (generated_at differs).
export async function pollLive(o: {
  feedUrl: string;
  expectGeneratedAt: number;
  team: string;
  helperd: string;
  pkgSha: string;
  pkgSize: number;
  deadlineMs: number;
  intervalMs: number;
  workDir: string;
}): Promise<PollResult> {
  const t0 = Date.now();
  let attempts = 0;
  let why = 'not tried';
  const feedPath = resolve(o.workDir, 'feed.json');
  const sigPath = resolve(o.workDir, 'feed.json.sig');
  mkdirSync(o.workDir, { recursive: true });
  for (;;) {
    attempts++;
    try {
      const [fr, sr] = await Promise.all([
        fetch(o.feedUrl, { cache: 'no-store' }),
        fetch(`${o.feedUrl}.sig`, { cache: 'no-store' }),
      ]);
      if (!fr.ok || !sr.ok) throw new Error(`HTTP ${fr.status} feed, ${sr.status} sig`);
      const feedBytes = Buffer.from(await fr.arrayBuffer());
      writeFileSync(feedPath, feedBytes);
      writeFileSync(sigPath, Buffer.from(await sr.arrayBuffer()));
      const gen = Number(JSON.parse(feedBytes.toString('utf8')).generated_at);
      if (gen !== o.expectGeneratedAt) throw new Error(`live feed generated_at ${gen}, expected ${o.expectGeneratedAt}`);
      const chk = await run(o.helperd, ['--check-feed', feedPath, sigPath, o.team]);
      if (chk.code !== 0) throw new Error(`--check-feed refused the live pair: ${chk.out.trim().split('\n').pop()}`);
      const rel = JSON.parse(feedBytes.toString('utf8')).releases?.[0];
      if (!rel?.url) throw new Error('the live feed lists no release');
      const pr = await fetch(rel.url, { cache: 'no-store' });
      if (!pr.ok) throw new Error(`pkg HTTP ${pr.status}`);
      const pkg = Buffer.from(await pr.arrayBuffer());
      const sha = createHash('sha256').update(pkg).digest('hex');
      if (sha !== o.pkgSha || pkg.length !== o.pkgSize) throw new Error(`live pkg is sha ${sha.slice(0, 12)} size ${pkg.length}`);
      return { ok: true, attempts, ms: Date.now() - t0, why: 'live pair passes --check-feed; pkg sha256 and size match' };
    } catch (e) {
      why = e instanceof Error ? e.message : String(e);
    }
    if (Date.now() - t0 + o.intervalMs > o.deadlineMs) return { ok: false, attempts, ms: Date.now() - t0, why };
    await new Promise((r) => setTimeout(r, o.intervalMs));
  }
}

function run(cmd: string, args: string[], opt: { cwd?: string; env?: NodeJS.ProcessEnv } = {}): Promise<{ code: number; out: string }> {
  return new Promise((res) => {
    const p = spawn(cmd, args, { ...opt, stdio: ['ignore', 'pipe', 'pipe'] });
    let out = '';
    p.stdout.on('data', (d) => (out += d));
    p.stderr.on('data', (d) => (out += d));
    p.on('error', (e) => res({ code: 127, out: String(e) }));
    p.on('close', (code) => res({ code: code ?? 1, out }));
  });
}

type Lane = { child: ReturnType<typeof spawn>; done: Promise<number>; log: string };

// A long step in its own process group, its output in a log file, so a failed gate can stop the build.
function lane(name: string, cmd: string, args: string[], cwd: string, env: NodeJS.ProcessEnv, logDir: string): Lane {
  const log = join(logDir, `${name}.log`);
  const out = createWriteStream(log);
  const child = spawn(cmd, args, { cwd, env, detached: true, stdio: ['ignore', 'pipe', 'pipe'] });
  child.stdout?.pipe(out, { end: false });
  child.stderr?.pipe(out, { end: false });
  const done = new Promise<number>((res) => {
    child.on('error', () => res(127));
    child.on('close', (c) => {
      out.end();
      res(c ?? 1);
    });
  });
  return { child, done, log };
}
function stop(l: Lane): void {
  try {
    if (l.child.pid) process.kill(-l.child.pid, 'SIGTERM');
  } catch {
    /* already gone */
  }
}

const sh = (cwd: string, args: string[]): string => execFileSync('git', args, { cwd, encoding: 'utf8' }).trim();
const secs = (t0: number): string => `${((Date.now() - t0) / 1000).toFixed(0)}s`;
const say = (m: string): void => console.log(`release: ${m}`);
const gateRecord = (root: string, rev: string): boolean => {
  try {
    execFileSync('sh', ['scripts/ci.sh', '--lookup', rev], { cwd: root, stdio: 'ignore' });
    return true;
  } catch {
    return false;
  }
};

async function prepare(root: string, version: string, oldHelperd: string | undefined): Promise<number> {
  const T0 = Date.now();
  if (!/^\d+\.\d+\.\d+$/.test(version)) throw new Error('--version must be X.Y.Z');
  // The signed feed carries this version's section (publish-layout writes it): no release without one.
  releaseNotes(readFileSync(join(root, 'CHANGELOG.md'), 'utf8'), version);
  const env = process.env;
  const need = (a: string[], what: string): void => {
    if (!a.some((k) => env[k])) throw new Error(`${what}: set one of ${a.join(', ')}`);
  };
  need(['BOLD_SIGN_P12', 'BOLD_SIGN_APP'], 'no application identity');
  need(['BOLD_INSTALLER_P12', 'BOLD_SIGN_INSTALLER'], 'no installer identity');
  if (!env.BOLD_NOTARY_PROFILE && !(env.BOLD_NOTARY_KEY && env.BOLD_NOTARY_KEY_ID && env.BOLD_NOTARY_ISSUER)) {
    throw new Error('no notary credentials: a release is notarized');
  }
  if (!/^[A-Z0-9]{10}$/.test(env.BOLD_TEAM_ID ?? '')) throw new Error('BOLD_TEAM_ID must be the Team ID');
  if (!env.BOLD_FEED_URL?.startsWith('https://')) throw new Error('BOLD_FEED_URL must be https://');
  if (sh(root, ['status', '--porcelain'])) throw new Error('the tree is not clean: commit first (the gate record names a tree)');
  const commit = sh(root, ['rev-parse', 'HEAD']);
  const tree = sh(root, ['rev-parse', `${commit}^{tree}`]);
  const out = join(root, 'dist', `release-${version}`);
  const logs = join(root, 'dist', `release-${version}.logs`);
  rmSync(out, { recursive: true, force: true });
  rmSync(logs, { recursive: true, force: true });
  mkdirSync(logs, { recursive: true });
  const target = 'target/release-build';

  // Build lane: build-pkg (its own target dir), then publish-layout into the staging dir.
  const buildScript = `set -eu
nice -n 10 sh scripts/release/build-pkg
sh scripts/release/publish-layout dist/BoldOS-${version}.pkg --out dist/release-${version}`;
  const B = lane('build', 'sh', ['-c', buildScript], root, { ...env, BOLD_VERSION: version, CARGO_TARGET_DIR: target, CARGO_BUILD_JOBS: env.CARGO_BUILD_JOBS ?? '3' }, logs);
  say(`build + notarize started (log ${B.log})`);

  // Gate lane.
  const gateStart = Date.now();
  const decision = decideGate({
    ancestors: sh(root, ['rev-list', '--first-parent', '-n', '200', commit]).split('\n'),
    lookup: (rev) => gateRecord(root, rev),
    changed: (base) => sh(root, ['diff', '--name-only', `${base}..${commit}`]).split('\n').filter(Boolean),
  });
  let gateDesc = '';
  let G: Lane | undefined;
  let gateDone: Promise<number>;
  if (decision.mode === 'record') {
    gateDesc = `record for tree ${tree.slice(0, 12)}`;
    gateDone = Promise.resolve(0);
  } else if (decision.mode === 'pin-only') {
    gateDesc = `pin-only (only ${PIN_FILE} changed since gated ${decision.base.slice(0, 12)})`;
    G = lane('gate', 'sh', ['-c', `set -eu
nice -n 10 cargo test --offline --locked -p bold-helperd --test catalog
sh scripts/ci.sh --record "pin-only from ${decision.base.slice(0, 12)}" 0 ${commit}`], root, { ...env, CARGO_BUILD_JOBS: '2' }, logs);
    gateDone = G.done;
  } else {
    gateDesc = 'full gate, three lanes';
    G = lane('gate', 'nice', ['-n', '10', 'sh', 'scripts/ci.sh'], root, { ...env, CARGO_BUILD_JOBS: '2' }, logs);
    gateDone = G.done;
  }
  say(`gate: ${gateDesc}`);

  let gateCode = -1;
  let gateSecs = '0s';
  let buildCode = -1;
  const gp = gateDone.then((c) => {
    gateCode = c;
    gateSecs = secs(gateStart);
    say(`gate ${c === 0 ? 'passed' : 'FAILED'} after ${secs(gateStart)}`);
    if (c !== 0) stop(B);
    return c;
  });
  const bp = B.done.then((c) => {
    buildCode = c;
    say(`build ${c === 0 ? 'done' : 'FAILED'} after ${secs(T0)}`);
    return c;
  });
  await Promise.all([gp, bp]);

  // Verify lane: needs the staged release.
  const checks: [string, boolean, string][] = [];
  let sha = '';
  let size = 0;
  let generatedAt = 0;
  const feedPath = join(out, 'releases', 'feed.json');
  if (buildCode === 0 && existsSync(feedPath)) {
    const V0 = Date.now();
    const pkgPath = join(out, 'releases', `BoldOS-${version}.pkg`);
    const feed = JSON.parse(readFileSync(feedPath, 'utf8'));
    generatedAt = Number(feed.generated_at);
    const rel = feed.releases?.[0];
    const bytes = readFileSync(pkgPath);
    sha = createHash('sha256').update(bytes).digest('hex');
    size = bytes.length;
    checks.push(['feed names this pkg (sha256, size, version)', rel?.sha256 === sha && rel?.size === size && rel?.version === version, `${sha.slice(0, 12)} ${size}`]);
    const newHelperd = join(root, target, 'release', 'bold-helperd');
    const sig = `${feedPath}.sig`;
    const team = env.BOLD_TEAM_ID as string;
    const [a, b, c, d, e] = await Promise.all([
      run(newHelperd, ['--check-feed', feedPath, sig, team]),
      oldHelperd ? run(oldHelperd, ['--check-feed', feedPath, sig, team]) : Promise.resolve(undefined),
      run('pkgutil', ['--check-signature', pkgPath]),
      run('xcrun', ['stapler', 'validate', pkgPath]),
      run('spctl', ['-a', '-vv', '-t', 'install', pkgPath]),
    ]);
    checks.push(['feed pair passes the new bold-helperd --check-feed', a.code === 0, '']);
    if (b) checks.push(['feed pair passes the old bold-helperd --check-feed', b.code === 0, '']);
    else say('no --old-helperd given: the old-binary feed check was NOT run');
    checks.push(['pkgutil: notarized Developer ID Installer', c.code === 0 && /Notarization: trusted by the Apple notary service/.test(c.out), '']);
    checks.push(['stapler validate', d.code === 0, '']);
    checks.push(['spctl accepts the pkg', e.code === 0, '']);
    say(`verify took ${secs(V0)}`);
  }

  checks.push(['the checkout did not change during the build', sameCheckout(root, commit), '']);
  const gateOk = gateCode === 0;
  const verifyOk = checks.length > 0 && checks.every((c) => c[1]);
  const go = gateOk && buildCode === 0 && verifyOk;
  console.log('\nrelease: ---- go / no-go ----');
  console.log(`  commit ${commit.slice(0, 12)}  tree ${tree.slice(0, 12)}  version ${version}`);
  console.log(`  gate        ${gateOk ? 'ok' : 'FAILED'}   ${gateDesc}  (${gateSecs}, ${decision.mode === 'record' ? 'no run' : 'ran'})`);
  console.log(`  build       ${buildCode === 0 ? 'ok' : 'FAILED'}   signed, notarized, stapled, laid out in ${out}`);
  for (const [n, ok, x] of checks) console.log(`  ${ok ? 'ok    ' : 'FAILED'}      ${n} ${x}`);
  console.log(`  total ${secs(T0)}`);
  console.log(go ? 'release: GO' : 'release: NO-GO');
  writeFileSync(join(logs, 'go.json'), JSON.stringify({ verdict: go ? 'GO' : 'NO-GO', version, commit, tree, gate: gateDesc, sha256: sha, size, generated_at: generatedAt, out }, null, 1) + '\n');
  if (go) writeFileSync(join(out, 'go.json'), readFileSync(join(logs, 'go.json')));
  return go ? 0 : 1;
}

// The checkout is still `commit`, with nothing edited or added: build-pkg reads the working tree for minutes.
export const sameCheckout = (root: string, commit: string): boolean =>
  sh(root, ['rev-parse', 'HEAD']) === commit && !sh(root, ['status', '--porcelain']);

// What the publishing verbs need from outside. A test gives a local server, a stand-in helperd and a fake site.
export type Site = { root: string; site: string; feedUrl: string; team: string; helperd: string; now: () => number; pollMs?: number; liveMs?: number;
  payload: (pkg: string, version: string) => Promise<string> };

type Go = { version: string; commit: string; tree: string; gate: string; sha256: string; size: number; generated_at: number };
const FEED_FILES = ['feed.json', 'feed.json.sig'];
const stagedDir = (root: string, version: string): string => join(root, 'dist', `release-${version}`);
const short = (x: unknown): string => String(x).slice(0, 12);

function readGo(root: string, version: string): Go {
  const goPath = join(stagedDir(root, version), 'go.json');
  if (!existsSync(goPath)) throw new Error(`no ${goPath}: run prepare first (a NO-GO writes none there)`);
  const go = JSON.parse(readFileSync(goPath, 'utf8'));
  if (go.verdict !== 'GO' || go.version !== version) throw new Error('go.json is not a GO for this version');
  return go;
}
// The hash that beta-proof.sh makes of an installed release, here over the package's own files.
export async function payloadDigest(root: string, pkg: string, version: string): Promise<string> {
  const tmp = mkdtempSync(join(tmpdir(), 'rel-pkg-'));
  try {
    const x = await run('pkgutil', ['--expand-full', pkg, join(tmp, 'x')]);
    if (x.code !== 0) throw new Error(`pkgutil cannot open ${pkg}: ${x.out.trim()}`);
    const d = await run('sh', [join(root, 'scripts/release/beta-proof.sh'), '--digest', join(tmp, 'x/boldos-component.pkg/Payload/Library/BoldOS/releases', version)]);
    if (d.code !== 0 || !/^[0-9a-f]{64}\n$/.test(d.out)) throw new Error(`no files of ${version} in ${pkg}: ${d.out.trim()}`);
    return d.out.trim();
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}
// The feed that the site offers: the later signed of its last commit and its files. They differ after a stop whose commit failed (the
// files are live) and after a publish that was cut short (they are not). For both, the later one is the safe answer.
const headFeed = (s: Site, ring: Ring): Feed | undefined => {
  const at = `${ringDir(ring)}/feed.json`;
  return sh(s.site, ['ls-tree', '--name-only', 'HEAD', at]) ? readFeed(sh(s.site, ['show', `HEAD:${at}`])) : undefined;
};
const siteFeed = (s: Site, ring: Ring): Feed | undefined => {
  const head = headFeed(s, ring);
  try {
    const file = readFeed(readFileSync(join(s.site, ringDir(ring), 'feed.json'), 'utf8'));
    return head && head.generatedAt >= file.generatedAt ? head : file;
  } catch {
    return head; // no file, or half a file
  }
};
const poll = (s: Site, ring: Ring, f: Feed, deadlineMs: number): Promise<PollResult> => {
  const work = mkdtempSync(join(tmpdir(), 'rel-poll-'));
  return pollLive({
    feedUrl: ringUrl(s.feedUrl, ring), expectGeneratedAt: f.generatedAt, team: s.team, helperd: s.helperd,
    pkgSha: f.sha256, pkgSize: f.size, deadlineMs, intervalMs: s.pollMs ?? 2_000, workDir: work,
  }).finally(() => rmSync(work, { recursive: true, force: true }));
};

// The checks that every release needs before either feed offers it: the files prepare left, where the commit comes from, the holds
// on origin's main (never this checkout's copy, which can be old), and the feed's time. It prints the plan as it goes.
function checkRelease(s: Site, ring: Ring, version: string): { feed: Feed; problems: string[] } {
  const go = readGo(s.root, version);
  const rel = join(stagedDir(s.root, version), 'releases');
  const feed = readFeed(readFileSync(join(rel, 'feed.json'), 'utf8'));
  sh(s.root, ['fetch', '-q', 'origin']);
  const source = releaseSource(s.root, go.commit, go.tree, (rev) => gateRecord(s.root, rev));
  console.log(`  release     BoldOS ${version}, commit ${short(go.commit)}, sha256 ${short(go.sha256)}, gate: ${go.gate}`);
  for (const l of sourceLines(source)) console.log(l);
  const problems = source.problems.map((p) => `commit ${short(go.commit)} cannot be released: ${p}`);

  const pkg = readFileSync(join(rel, `BoldOS-${version}.pkg`));
  const sha = createHash('sha256').update(pkg).digest('hex');
  if (sha !== go.sha256 || feed.sha256 !== sha || feed.version !== version || feed.generatedAt !== go.generated_at) {
    problems.push('the files in dist are not the ones that got the GO');
  }
  if (feed.url !== s.feedUrl.replace(/feed\.json$/, `BoldOS-${version}.pkg`)) problems.push(`the feed names another place for the package: ${feed.url}`);
  const there = join(s.site, ringDir('stable'), `BoldOS-${version}.pkg`);
  if (existsSync(there) && !readFileSync(there).equals(pkg)) problems.push(`the site already has another BoldOS-${version}.pkg: give this build a new version`);

  const at = `refs/remotes/origin/main:${HOLDS_FILE}`;
  const holds = sh(s.root, ['ls-tree', '--name-only', 'refs/remotes/origin/main', HOLDS_FILE]) ? sh(s.root, ['show', at]) : '';
  const h = judgeHolds(holds, ring, s.now());
  problems.push(...h.problems, ...h.blocks.map((x) => `a hold blocks ${ring}: ${holdLine(x)}`));
  console.log(`  holds       ${h.blocks.length} in force for ${ring}`);
  for (const x of h.ended) console.log(`              ended, does not block: ${holdLine(x)}`);
  // A Mac refuses a feed that is older than the last one it accepted, from either feed.
  for (const r of ['beta', 'stable'] as Ring[]) {
    const f = siteFeed(s, r);
    if (f && f.generatedAt > feed.generatedAt) problems.push(`the ${r} feed (BoldOS ${f.version}) was signed after this one, so Macs would refuse this one: prepare a new version`);
  }
  const live = siteFeed(s, 'stable')?.version;
  if (live && higher(live, version)) problems.push(`the stable feed already offers ${live}, which is higher`);
  return { feed, problems };
}

// Copy the files into the site, commit them there, deploy the site, and wait until each ring's live pair verifies. A copy or a commit
// that fails is undone, so the next run finds a clean site. `anyway` (stop) goes on without the commit: what is live matters more.
async function publish(s: Site, from: string, rings: Ring[], feed: Feed, message: string, anyway = false): Promise<number> {
  const pkg = `BoldOS-${feed.version}.pkg`;
  const copies = rings.flatMap((r) => FEED_FILES.map((f) => ({ from: join(from, f), to: join(s.site, ringDir(r), f) })));
  copies.unshift({ from: join(from, pkg), to: join(s.site, ringDir('stable'), pkg) });
  const before = copies.map((c) => (existsSync(c.to) ? readFileSync(c.to) : undefined));
  try {
    for (const c of copies) {
      mkdirSync(dirname(c.to), { recursive: true });
      copyFileSync(c.from, c.to);
    }
    const paths = copies.map((c) => relative(s.site, c.to));
    sh(s.site, ['add', '--', ...paths]);
    // Nothing to commit: an earlier run got this far and its deploy failed. Deploy again.
    if (sh(s.site, ['status', '--porcelain', '--', ...paths])) sh(s.site, ['commit', '-m', message, '--', ...paths]);
  } catch (e) {
    const why = e instanceof Error ? e.message : String(e);
    if (!anyway) {
      copies.forEach((c, i) => (before[i] ? writeFileSync(c.to, before[i]) : rmSync(c.to, { force: true })));
      await run('git', ['reset', '-q', '--', 'public'], { cwd: s.site });
      throw new Error(`nothing was published, the site is as before: ${why}`);
    }
    if (!copies.every((c) => existsSync(c.to) && readFileSync(c.to).equals(readFileSync(c.from)))) throw e;
    say(`WARNING: not committed in the site, commit it by hand: ${why}`);
  }
  const D0 = Date.now();
  const dep = await run('sh', ['tools/deploy.sh'], { cwd: s.site });
  say(`site deploy exit ${dep.code} after ${secs(D0)}`);
  if (dep.code !== 0) {
    console.log(dep.out.split('\n').slice(-8).join('\n'));
    // For a stop only the feeds count: another file of the site can differ, and the stop is live.
    if (!anyway) return 1;
  }
  const live = await Promise.all(rings.map((r) => poll(s, r, feed, s.liveMs ?? 180_000)));
  live.forEach((r, i) => say(`${rings[i]} live check: ${r.ok ? 'PASS' : 'FAIL'} after ${r.attempts} attempt(s), ${(r.ms / 1000).toFixed(1)}s: ${r.why}`));
  return live.every((r) => r.ok) ? 0 : 1;
}
const siteDirt = (s: Site): string => sh(s.site, ['status', '--porcelain', '--', 'public']);
function siteProblems(s: Site): string[] {
  const no: string[] = [];
  if (siteDirt(s)) {
    const open = (['stable', 'beta'] as Ring[]).filter((r) => siteFeed(s, r)?.generatedAt !== headFeed(s, r)?.generatedAt);
    no.push(open.length
      ? `the site holds a ${open.join(' and a ')} feed that is not committed. Compare it with ${ringUrl(s.feedUrl, open[0])}. The same: a stop is live, so commit public/releases. Not the same: a publish was cut short, so git restore --staged --worktree public/releases, then git clean public/releases`
      : 'the site has uncommitted changes in public/');
  }
  if (!existsSync(s.helperd)) no.push(`no ${s.helperd}: the live check needs it (prepare builds it)`);
  return no;
}
function refuse(problems: string[]): void {
  if (problems.length) throw new Error(`refused:\n${problems.map((p) => `  - ${p}`).join('\n')}`);
}
function planOnly(yes: boolean): boolean {
  if (!yes) say('plan only, nothing was written. It changes a public feed: pass --yes (only the lead runs it)');
  return !yes;
}

export async function deployBeta(s: Site, version: string, yes: boolean): Promise<number> {
  const { feed, problems } = checkRelease(s, 'beta', version);
  console.log(`  beta feed   ${siteFeed(s, 'beta')?.version ?? 'none'} -> ${version} at ${ringUrl(s.feedUrl, 'beta')}; the stable feed stays`);
  refuse([...problems, ...siteProblems(s)]);
  if (planOnly(yes)) return 0;
  return publish(s, join(stagedDir(s.root, version), 'releases'), ['beta'], feed, `releases: BoldOS ${version} on the beta feed`);
}

const MIN_DAYS_LEFT = 7;
export async function promote(s: Site, version: string, proofPath: string, yes: boolean): Promise<number> {
  const { feed, problems } = checkRelease(s, 'stable', version);
  const from = join(stagedDir(s.root, version), 'releases');
  const stable = siteFeed(s, 'stable');
  console.log(`  stable feed ${stable?.version ?? 'none'} -> ${version} at ${s.feedUrl}, the bytes of the beta feed`);
  const beta = join(s.site, ringDir('beta'));
  if (!FEED_FILES.every((f) => existsSync(join(beta, f)) && readFileSync(join(beta, f)).equals(readFileSync(join(from, f))))) {
    problems.push('the beta feed does not hold this build: run deploy --ring beta first');
  } else {
    const live = await poll(s, 'beta', feed, 5 * (s.pollMs ?? 2_000));
    if (!live.ok) problems.push(`the live beta feed is not this build: ${live.why}`);
  }
  let proof: unknown;
  try {
    proof = JSON.parse(readFileSync(proofPath, 'utf8'));
  } catch (e) {
    problems.push(`the proof does not read: ${e instanceof Error ? e.message : e}`);
  }
  if (proof !== undefined) {
    const payload = await s.payload(join(from, `BoldOS-${version}.pkg`), version);
    const no = judgeProof(proof, { ...feed, payload }, ringUrl(s.feedUrl, 'beta'), s.now());
    problems.push(...no.map((p) => `no beta proof: ${p}`));
    if (!no.length) console.log('  beta proof  a Mac committed it from the beta feed and read the feed twice after that');
  }
  const days = (feed.expiresAt * 1000 - s.now()) / 86_400_000;
  if (days < MIN_DAYS_LEFT) problems.push(`the feed expires in ${days.toFixed(1)} days, and a Mac takes no update from an expired feed: prepare a new version`);
  refuse([...problems, ...siteProblems(s)]);
  if (planOnly(yes)) return 0;
  const code = await publish(s, from, ['stable'], feed, `releases: BoldOS ${version}, promoted from the beta feed`);
  if (code === 0) copyFileSync(proofPath, join(stagedDir(s.root, version), 'beta-proof.json'));
  return code;
}

// The emergency stop: both feeds offer an older release again, with a new signature, so no more Macs take the bad one. It never
// moves a Mac down. It reads no hold, no go.json and no gate: nothing may stand in its way. Without --yes it signs and checks, so
// a missing key shows before the emergency.
export async function stopFeed(s: Site, version: string, yes: boolean): Promise<number> {
  const pkg = join(s.site, ringDir('stable'), `BoldOS-${version}.pkg`);
  if (!existsSync(pkg)) throw new Error(`the site has no BoldOS-${version}.pkg`);
  // Only a release that the stable feed has offered: a build that was on the beta feed alone has no other way to stable than promote.
  if (!sh(s.site, ['log', '--format=%h', '-n', '1', `-SBoldOS-${version}.pkg`, '--', `${ringDir('stable')}/feed.json`])) {
    throw new Error(`the stable feed never offered ${version}`);
  }
  // The same version is good: a stop whose deploy failed runs again. A higher one is the bad release, or one that was stopped before.
  const now = siteFeed(s, 'stable')?.version;
  if (now && higher(version, now)) throw new Error(`the stable feed offers ${now}: stop goes to an older release, not up to ${version}. If that feed is not live, run stop with ${now} again`);
  if (!existsSync(s.helperd)) throw new Error(`no ${s.helperd}: run stop from the checkout that prepared a release`);
  const dirt = siteDirt(s);
  if (dirt) say(`WARNING: these uncommitted changes in the site go live with the stop:\n${dirt}`);
  const tmp = mkdtempSync(join(tmpdir(), 'rel-stop-'));
  try {
    const base = s.feedUrl.replace(/\/feed\.json$/, '');
    const lay = await run('sh', ['scripts/release/publish-layout', pkg, '--out', tmp, '--base-url', base], {
      cwd: s.root, env: { ...process.env, BOLD_TEAM_ID: s.team, CARGO_TARGET_DIR: 'target/release-build' },
    });
    if (lay.code !== 0) throw new Error(`publish-layout refused: ${lay.out.trim().split('\n').slice(-3).join(' | ')}`);
    const from = join(tmp, 'releases');
    const feed = readFeed(readFileSync(join(from, 'feed.json'), 'utf8'));
    const rings = (['stable', 'beta'] as Ring[]).filter((r) => r === 'stable' || siteFeed(s, r) || existsSync(join(s.site, ringDir(r), 'feed.json')));
    for (const r of rings) {
      const f = siteFeed(s, r);
      if (!f) continue;
      console.log(`  ${r.padEnd(12)}${f.version} -> ${version}`);
      if (f.generatedAt >= feed.generatedAt) throw new Error(`the ${r} feed is not older than the new signature: check this Mac's clock`);
    }
    say(`STOP: a signed feed that offers ${version} is ready. A Mac that already took a newer release stays there. No hold was read`);
    if (planOnly(yes)) return 0;
    return await publish(s, from, rings, feed, `releases: STOP, the feed offers BoldOS ${version} again`, true);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}

const USAGE = `usage: release.mts prepare --version X.Y.Z [--old-helperd PATH]
       release.mts deploy  --ring beta --version X.Y.Z --site DIR [--yes]
       release.mts promote --version X.Y.Z --proof FILE --site DIR [--yes]
       release.mts stop    --version OLDER --site DIR [--yes]`;

async function main(): Promise<number> {
  const { positionals, values } = parseArgs({
    allowPositionals: true,
    options: {
      version: { type: 'string' },
      'old-helperd': { type: 'string' },
      ring: { type: 'string' },
      proof: { type: 'string' },
      site: { type: 'string' },
      yes: { type: 'boolean', default: false },
    },
  });
  const root = resolve(new URL('../..', import.meta.url).pathname);
  const [verb, ...more] = positionals;
  const { version, site, yes } = values;
  if (!version || more.length || !['prepare', 'deploy', 'promote', 'stop'].includes(verb)) {
    console.error(USAGE);
    return 64;
  }
  if (!/^\d+\.\d+\.\d+$/.test(version)) throw new Error('--version must be X.Y.Z');
  if (verb === 'prepare') return prepare(root, version, values['old-helperd']);
  if (!site) throw new Error(`${verb} needs --site DIR`);
  const feedUrl = process.env.BOLD_FEED_URL ?? '';
  const team = process.env.BOLD_TEAM_ID ?? '';
  if (!/^https:\/\/.+\/feed\.json$/.test(feedUrl)) throw new Error('BOLD_FEED_URL must be the stable feed, https://.../feed.json');
  if (!/^[A-Z0-9]{10}$/.test(team)) throw new Error('BOLD_TEAM_ID must be the Team ID');
  const s: Site = { root, site: resolve(site), feedUrl, team, helperd: join(root, 'target/release-build/release/bold-helperd'), now: Date.now,
    payload: (pkg, v) => payloadDigest(root, pkg, v) };
  if (verb === 'stop') return stopFeed(s, version, yes);
  if (verb === 'promote') {
    if (!values.proof) throw new Error('promote needs --proof FILE: the output of scripts/release/beta-proof.sh on a Mac that reads the beta feed');
    return promote(s, version, resolve(values.proof), yes);
  }
  if (values.ring !== 'beta') throw new Error('deploy needs --ring beta. The stable feed changes only by promote, or by stop');
  return deployBeta(s, version, yes);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().then(
    (c) => process.exit(c),
    (e) => {
      console.error(`release: ${e instanceof Error ? e.message : e}`);
      process.exit(1);
    },
  );
}
