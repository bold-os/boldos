// tests/release-rings.test.mts: the beta feed, promote, the holds file and the emergency stop (scripts/release/release.mts and rings.mts).
// Run by scripts/ci.sh (misc lane). Real here: git, the files, the poll, beta-proof.sh. Stand-ins: the site's deploy (a copy to a folder that
// a local server serves), bold-helperd --check-feed, ci.sh, publish-layout's signature and the Mac. Nothing leaves this Mac.
import { describe, test as one } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createServer } from 'node:http';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { deployBeta, promote, stopFeed, type Site } from '../scripts/release/release.mts';
import { HOLDS_FILE, judgeHolds, judgeProof, ringUrl } from '../scripts/release/rings.mts';

const NOW = Date.parse('2026-12-24T12:00:00Z');
const T = NOW / 1000;
const sha = (b: Buffer | string): string => createHash('sha256').update(b).digest('hex');
const put = (p: string, text: string | Buffer, mode?: number): void => {
  mkdirSync(dirname(p), { recursive: true });
  writeFileSync(p, text);
  if (mode) chmodSync(p, mode);
};
const git = (cwd: string, ...a: string[]): string =>
  execFileSync('git', a, { cwd, encoding: 'utf8', stdio: 'pipe' }).trim();
const hold = (o: object = {}) => ({ fault: 'the update stops Mes', owner: 's5', ends: '2026-12-24T18:00Z', lifts: 'a green run', rings: ['beta', 'stable'], ...o });
const holds = (...h: object[]): string => JSON.stringify({ format: 'boldos.holds/1', holds: h });

// The tests run side by side: each has its own folder, and git is slow on a busy Mac.
const all: Parameters<typeof one>[] = [];
const test = (name: string, fn: (t: any) => unknown): void => void all.push([name, fn as any]);

test('holds: one in force blocks its feed, an ended one does not, and a file that does not read right blocks', () => {
  const j = (text: string, ring: 'beta' | 'stable' = 'stable') => {
    const r = judgeHolds(text, ring, NOW);
    return [r.blocks.length, r.ended.length, r.problems.length];
  };
  assert.deepEqual(j(holds()), [0, 0, 0]);
  assert.deepEqual(j(holds(hold())), [1, 0, 0]);
  assert.deepEqual(j(holds(hold({ ends: '2026-12-24T12:00Z' }))), [0, 1, 0]);
  assert.deepEqual(j(holds(hold({ ends: '2026-12-24T07:01-05:00' }))), [1, 0, 0]); // 12:01 UTC
  assert.deepEqual([j(holds(hold({ rings: ['stable'] })), 'beta'), j(holds(hold({ rings: ['stable'] })))], [[0, 0, 0], [1, 0, 0]]);
  for (const bad of [{ owner: '' }, { fault: undefined }, { lifts: ' ' }, { ends: 'tomorrow' }, { ends: '2026-12-24T18:00' }, { ends: '2027-06-01T00:00Z' }, { rings: [] }, { rings: ['prod'] }]) {
    assert.deepEqual(j(holds(hold(bad))), [0, 0, 1], JSON.stringify(bad));
  }
  assert.deepEqual([j(''), j('{"holds":[]}'), j('{"format":"boldos.holds/1"}')], [[0, 0, 1], [0, 0, 1], [0, 0, 1]]);
  // The file in this tree reads right.
  assert.deepEqual(judgeHolds(readFileSync(new URL(`../${HOLDS_FILE}`, import.meta.url), 'utf8'), 'stable', Date.now()).problems, []);
});

const at = (min: number): string => new Date(NOW + min * 60_000).toISOString();
const BETA = 'https://x.test/releases/beta/feed.json';
const check = (min: number, state = 'current') => ({ id: 'update.step', ts: at(min), data: { step: 'check', state } });
const REL = { version: '0.1.95', generatedAt: T, payload: 'files of 0.1.95' };
const goodProof = (url = BETA) => ({
  format: 'boldos.beta-proof/1', read_at: at(-30), feed_url: url, payload: 'files of 0.1.95',
  accepted: { generated_at: T, expires_at: T + 30 * 86400, accepted: at(1) },
  status: { data: { update: { state: 'current', installed: '0.1.95', last: { result: 'committed', from: '0.1.94', to: '0.1.95', at: at(12) } } } },
  checks: [check(1, 'available'), check(20), check(35)],
});

test('proof: only a commit from this very feed, with the last two checks good, is a proof', () => {
  const j = (change: (p: any) => void): string => {
    const p = goodProof();
    change(p);
    return judgeProof(p, REL, BETA, NOW).join('; ');
  };
  assert.equal(j(() => {}), '');
  assert.match(j((p) => (p.feed_url = 'https://x.test/releases/feed.json')), /the Mac reads/);
  assert.match(j((p) => (p.status.data.update.last.result = 'rolled-back')), /has not committed/);
  assert.match(j((p) => (p.status.data.update.last.to = '0.1.94')), /has not committed/);
  assert.match(j((p) => (p.status = {})), /has not committed/);
  assert.match(j((p) => (p.accepted.generated_at = T - 5)), /not this release/);
  assert.match(j((p) => (p.accepted = null)), /not this release/);
  assert.match(j((p) => (p.accepted.accepted = at(13))), /before it read this feed/);
  // The version, the feed and the times are right, but a person had staged an earlier build of the same version.
  assert.match(j((p) => (p.payload = 'other files')), /that was another build/);
  assert.match(j((p) => (p.read_at = at(-7 * 60))), /at most 6 hours old/);
  assert.match(j((p) => delete p.read_at), /at most 6 hours old/);
  assert.match(j((p) => p.checks.pop()), /two good feed checks.*seen: current$/);
  assert.match(j((p) => p.checks.push(check(50, 'blocked'))), /seen: current, blocked/);
  assert.equal(j((p) => (p.checks = [check(20, 'blocked'), check(35), check(50)])), '');
  assert.match(j((p) => (p.checks = [check(20), check(20.1)])), /45 s apart/);
  assert.match(judgeProof({}, REL, BETA, NOW).join(), /not a boldos.beta-proof/);
});

test('beta-proof.sh: its output is a proof that judgeProof reads, and it fails when a file cannot be read', () => {
  const dir = mkdtempSync(join(tmpdir(), 'proof-'));
  const p = goodProof();
  const lines = [...p.checks, { id: 'update.step', ts: at(12), data: { step: 'committed' } }].map((e) => JSON.stringify(e)).join('\n');
  put(join(dir, 'boldos'), `#!/bin/sh\ncase "$1" in status) cat ${dir}/status ;; events) cat ${dir}/events ;; *) exit 9 ;; esac\n`, 0o755);
  put(join(dir, 'status'), JSON.stringify(p.status) + '\n');
  put(join(dir, 'events'), lines + '\n{"meta":{}}\n');
  put(join(dir, 'lib/anchor/feed_url'), BETA + '\n');
  put(join(dir, 'lib/releases/0.1.95/bin/a b'), 'x');
  put(join(dir, 'lib/releases/0.1.95/VERSION'), '0.1.95');
  symlinkSync('releases/0.1.95', join(dir, 'lib/current'));
  put(join(dir, 'state/update/feed-accepted.json'), JSON.stringify(p.accepted));
  const run = (...a: string[]): string =>
    execFileSync('sh', [new URL('../scripts/release/beta-proof.sh', import.meta.url).pathname, ...a], {
      encoding: 'utf8', stdio: 'pipe', env: { ...process.env, BOLD_PROOF_CLI: join(dir, 'boldos'), BOLD_PROOF_LIB: join(dir, 'lib'), BOLD_PROOF_STATE: join(dir, 'state') },
    });
  const out = JSON.parse(run());
  assert.equal(out.checks.length, 3);
  // The same hash as over the package's files; one other byte or one file more is another hash.
  const payload = run('--digest', join(dir, 'lib/releases/0.1.95')).trim();
  assert.match(payload, /^[0-9a-f]{64}$/);
  assert.deepEqual(judgeProof(out, { ...REL, payload }, BETA, Date.now()), []);
  put(join(dir, 'lib/releases/0.1.95/more'), '');
  assert.notEqual(JSON.parse(run()).payload, payload);
  put(join(dir, 'events'), '');
  assert.deepEqual(JSON.parse(run()).checks, []);
  rmSync(join(dir, 'state/update/feed-accepted.json'));
  assert.throws(run, /feed-accepted/);
});

// A BoldOS checkout with a GO for 0.1.95, and a site whose stable feed offers 0.1.94 after 0.1.92.
async function world(t: any) {
  for (const k of ['GIT_AUTHOR_NAME', 'GIT_COMMITTER_NAME']) process.env[k] = 't';
  for (const k of ['GIT_AUTHOR_EMAIL', 'GIT_COMMITTER_EMAIL']) process.env[k] = 't@example.com';
  const dir = mkdtempSync(join(tmpdir(), 'rings-'));
  const root = join(dir, 'work');
  const site = join(dir, 'site');
  const live = join(dir, 'live');
  const srv = createServer((req, res) => {
    const f = join(live, String(req.url));
    if (existsSync(f)) res.end(readFileSync(f));
    else { res.statusCode = 404; res.end(); }
  });
  // Never close an idle connection: a git call that blocks this process for 5 s let the next fetch meet a closed one.
  srv.keepAliveTimeout = 0;
  await new Promise<void>((r) => srv.listen(0, '127.0.0.1', r));
  t.after(() => { srv.close(); rmSync(dir, { recursive: true, force: true }); });
  const base = `http://127.0.0.1:${(srv.address() as { port: number }).port}/releases`;
  const mkFeed = (v: string, gen: number, pkg: string): string =>
    JSON.stringify({ format: 'boldos.feed/1', channel: 'stable', generated_at: gen, expires_at: gen + 30 * 86400, releases: [{ version: v, url: `${base}/BoldOS-${v}.pkg`, sha256: sha(pkg), size: pkg.length }] });
  const lay = (d: string, v: string, gen: number, pkg = `pkg ${v}`): void => {
    const f = mkFeed(v, gen, pkg);
    put(join(d, `BoldOS-${v}.pkg`), pkg);
    put(join(d, 'feed.json'), f);
    put(join(d, 'feed.json.sig'), `sig:${sha(f)}`);
  };

  const helperd = join(root, 'target/release-build/release/bold-helperd');
  put(helperd, '#!/bin/sh\n[ "$(cat "$3")" = "sig:$(shasum -a 256 "$2" | cut -d" " -f1)" ]\n', 0o755);
  put(join(root, '.gitignore'), 'target\ndist\n');
  put(join(root, 'scripts/ci.sh'), 'exit 0\n');
  // publish-layout's stand-in signs at the time in target/stop-at.
  put(join(root, 'scripts/release/publish-layout'), `set -eu; STOP_AT=$(cat target/stop-at)
v=$(basename "$1" .pkg | sed 's/BoldOS-//'); mkdir -p "$3/releases"; cp "$1" "$3/releases/"
printf '{"format":"boldos.feed/1","generated_at":%s,"expires_at":%s,"releases":[{"version":"%s","url":"%s/BoldOS-%s.pkg","sha256":"%s","size":%s}]}' "$STOP_AT" $((STOP_AT + 99999)) "$v" "$5" "$v" "$(shasum -a 256 "$1" | cut -d' ' -f1)" "$(wc -c < "$1" | tr -d ' ')" > "$3/releases/feed.json"
printf 'sig:%s' "$(shasum -a 256 "$3/releases/feed.json" | cut -d' ' -f1)" > "$3/releases/feed.json.sig"\n`);
  put(join(root, HOLDS_FILE), holds());
  git(dir, 'init', '-q', '--bare', 'origin.git');
  git(dir, 'init', '-q', '-b', 'main', 'work');
  git(root, 'remote', 'add', 'origin', join(dir, 'origin.git'));
  const push = (m: string): void => { git(root, 'add', '.'); git(root, 'commit', '-q', '-m', m); git(root, 'push', '-q', 'origin', 'main'); };
  push('start');
  const stage = (v: string, gen: number, pkg = `pkg ${v}`): void => {
    lay(join(root, `dist/release-${v}/releases`), v, gen, pkg);
    put(join(root, `dist/release-${v}/go.json`), JSON.stringify({ verdict: 'GO', version: v, commit: git(root, 'rev-parse', 'HEAD'), tree: git(root, 'rev-parse', 'HEAD^{tree}'), gate: 'record', sha256: sha(pkg), size: pkg.length, generated_at: gen }));
  };
  stage('0.1.95', T);

  put(join(site, 'tools/deploy.sh'), `[ ! -e ${dir}/down ] || exit 1\nrm -rf ${live}; cp -R public ${live}\n`);
  git(dir, 'init', '-q', '-b', 'main', 'site');
  for (const [v, gen] of [['0.1.92', T - 9000], ['0.1.94', T - 5000]] as const) {
    lay(join(site, 'public/releases'), v, gen);
    git(site, 'add', '.');
    git(site, 'commit', '-q', '-m', v);
  }
  execFileSync('sh', ['tools/deploy.sh'], { cwd: site });
  const s: Site = { root, site, feedUrl: `${base}/feed.json`, team: 'ABCDE12345', helperd, now: () => NOW, pollMs: 20, payload: async (p) => `files of ${readFileSync(p, 'utf8').slice(4)}` };
  const proof = join(dir, 'proof.json');
  put(proof, JSON.stringify(goodProof(ringUrl(s.feedUrl, 'beta'))));
  const pair = (d: string, ring = ''): string => readFileSync(join(d, ring, 'feed.json'), 'utf8') + readFileSync(join(d, ring, 'feed.json.sig'), 'utf8');
  return {
    s, dir, proof, stage, push, stopAt: (n: number) => put(join(root, 'target/stop-at'), String(n)), setHolds: (...h: object[]) => { put(join(root, HOLDS_FILE), holds(...h)); push('holds'); },
    staged: () => pair(join(root, 'dist/release-0.1.95/releases')),
    live: (ring = '') => pair(join(live, 'releases'), ring),
    offers: (ring = '') => JSON.parse(readFileSync(join(live, 'releases', ring, 'feed.json'), 'utf8')).releases[0].version,
    head: () => git(site, 'rev-parse', 'HEAD'), site,
  };
}

test('beta, then promote: the same bytes reach stable, and only after a proof', async (t) => {
  const w = await world(t);
  const start = w.head();
  await assert.rejects(promote(w.s, '0.1.95', w.proof, true), /run deploy --ring beta first/);
  assert.equal(await deployBeta(w.s, '0.1.95', false), 0);
  assert.equal(w.head(), start, 'a plan writes nothing');
  const stableBefore = w.live();
  assert.equal(await deployBeta(w.s, '0.1.95', true), 0);
  assert.equal(w.live('beta'), w.staged());
  assert.equal(w.live(), stableBefore, 'the stable feed did not move');

  put(join(w.dir, 'none.json'), JSON.stringify({ ...goodProof(ringUrl(w.s.feedUrl, 'beta')), checks: [] }));
  await assert.rejects(promote(w.s, '0.1.95', join(w.dir, 'none.json'), true), /no beta proof: two good feed checks/);
  await assert.rejects(promote(w.s, '0.1.95', join(w.dir, 'missing.json'), true), /the proof does not read/);
  await assert.rejects(promote({ ...w.s, now: () => NOW + 25 * 86_400_000 }, '0.1.95', w.proof, true), /expires in 5.0 days/);
  assert.equal(await promote(w.s, '0.1.95', w.proof, false), 0);
  assert.equal(w.live(), stableBefore, 'a plan writes nothing');
  assert.equal(await promote(w.s, '0.1.95', w.proof, true), 0);
  assert.equal(w.live(), w.staged());
  assert.equal(w.live('beta'), w.staged());
});

test('promote refuses a build that is not the one on the beta feed', async (t) => {
  const w = await world(t);
  assert.equal(await deployBeta(w.s, '0.1.95', true), 0);
  // The same version built again: another package, another signature.
  w.stage('0.1.95', T + 60, 'pkg 0.1.95 again');
  await assert.rejects(promote(w.s, '0.1.95', w.proof, true), (e: Error) => /does not hold this build/.test(e.message) && /give this build a new version/.test(e.message));
  await assert.rejects(deployBeta(w.s, '0.1.95', true), /give this build a new version/);
  // The right build again, but the live beta feed was changed behind the site.
  w.stage('0.1.95', T);
  put(join(w.dir, 'live/releases/beta/feed.json.sig'), 'other');
  await assert.rejects(promote(w.s, '0.1.95', w.proof, true), /live beta feed is not this build/);
});

test('a hold on origin blocks its feed until it ends; a failed deploy can run again', async (t) => {
  const w = await world(t);
  w.setHolds(hold({ rings: ['stable'] }));
  w.stage('0.1.95', T);
  put(join(w.dir, 'down'), '');
  assert.equal(await deployBeta(w.s, '0.1.95', true), 1);
  rmSync(join(w.dir, 'down'));
  assert.equal(await deployBeta(w.s, '0.1.95', true), 0, 'a hold on stable does not block beta');
  await assert.rejects(promote(w.s, '0.1.95', w.proof, true), /a hold blocks stable: the update stops Mes \(s5, ends/);
  // This checkout's copy does not count.
  put(join(w.s.root, HOLDS_FILE), holds());
  await assert.rejects(promote(w.s, '0.1.95', w.proof, true), /a hold blocks stable/);
  put(w.proof, JSON.stringify({ ...goodProof(ringUrl(w.s.feedUrl, 'beta')), read_at: at(7 * 60) }));
  assert.equal(await promote({ ...w.s, now: () => NOW + 7 * 3_600_000 }, '0.1.95', w.proof, true), 0, 'an ended hold does not block');
});

test('a publish that fails before its commit leaves the site as it was; stop goes on without the commit', async (t) => {
  const w = await world(t);
  const lock = join(w.site, '.git/index.lock');
  put(lock, '');
  await assert.rejects(deployBeta(w.s, '0.1.95', true), /the site is as before/);
  rmSync(lock);
  assert.equal(git(w.site, 'status', '--porcelain'), '');
  assert.equal(await deployBeta(w.s, '0.1.95', true), 0);
  // An emergency with a site that somebody is editing, and a git that does not commit.
  put(join(w.site, 'public/index.html'), 'half an edit');
  put(join(w.site, 'public/releases/feed.json'), 'half a copy');
  put(lock, '');
  w.stopAt(T + 100);
  assert.equal(await stopFeed(w.s, '0.1.92', true), 0);
  assert.deepEqual([w.offers(), w.offers('beta')], ['0.1.92', '0.1.92']);
  // That stop is live and not committed. Nothing goes back up over it, and nobody is told to restore the site without a look.
  rmSync(lock);
  w.stopAt(T + 200);
  await assert.rejects(stopFeed(w.s, '0.1.94', true), /not up to 0\.1\.94/);
  w.stage('0.1.96', T + 300);
  await assert.rejects(deployBeta(w.s, '0.1.96', true), /a stop is live, so commit public\/releases/);
  assert.equal(w.offers(), '0.1.92');
});

test('stop puts the stable feed back when its file is gone, and a deploy that complains about another file is still a stop', async (t) => {
  const w = await world(t);
  rmSync(join(w.site, 'public/releases/feed.json'));
  put(join(w.site, 'tools/deploy.sh'), readFileSync(join(w.site, 'tools/deploy.sh'), 'utf8') + 'exit 1\n');
  w.stopAt(T + 100);
  assert.equal(await stopFeed(w.s, '0.1.92', true), 0);
  assert.equal(w.offers(), '0.1.92');
  // The feeds are not live: a stop that did nothing says so.
  put(join(w.dir, 'down'), '');
  w.stopAt(T + 200);
  assert.equal(await stopFeed({ ...w.s, liveMs: 200 }, '0.1.92', true), 1);
});

test('a version below the stable one is refused', async (t) => {
  const w = await world(t);
  w.stage('0.1.93', T);
  await assert.rejects(deployBeta(w.s, '0.1.93', true), /already offers 0\.1\.94/);
});

test('no holds file on origin blocks', async (t) => {
  const w = await world(t);
  rmSync(join(w.s.root, HOLDS_FILE));
  w.push('no holds file');
  w.stage('0.1.95', T);
  await assert.rejects(deployBeta(w.s, '0.1.95', true), /holds\.json is missing or empty/);
});

test('stop: goes through a hold, moves both feeds, and a release signed before it cannot come back', async (t) => {
  const w = await world(t);
  assert.equal(await deployBeta(w.s, '0.1.95', true), 0);
  w.setHolds(hold());
  w.stopAt(T - 100);
  await assert.rejects(stopFeed(w.s, '0.1.92', true), /beta feed is not older/);
  w.stopAt(T + 100);
  await assert.rejects(stopFeed(w.s, '0.1.95', true), /stable feed never offered 0\.1\.95/);
  await assert.rejects(stopFeed(w.s, '0.1.70', true), /the site has no/);
  const before = w.head();
  assert.equal(await stopFeed(w.s, '0.1.92', false), 0);
  assert.deepEqual([w.head(), w.offers(), w.offers('beta')], [before, '0.1.94', '0.1.95']);
  assert.equal(await stopFeed(w.s, '0.1.92', true), 0);
  assert.deepEqual([w.offers(), w.offers('beta')], ['0.1.92', '0.1.92']);
  // Not back up to the release that was stopped, which the stable feed did offer. The same stop may run again.
  w.stopAt(T + 200);
  await assert.rejects(stopFeed(w.s, '0.1.94', true), /not up to 0\.1\.94/);
  assert.equal(await stopFeed(w.s, '0.1.92', true), 0);
  w.setHolds();
  w.stage('0.1.95', T);
  await assert.rejects(deployBeta(w.s, '0.1.95', true), /signed after this one/);
});

test('the command line: stable is reached only by promote or stop', () => {
  const cli = (...a: string[]): string => {
    try {
      return execFileSync('node', [new URL('../scripts/release/release.mts', import.meta.url).pathname, ...a], {
        encoding: 'utf8', stdio: 'pipe', env: { ...process.env, BOLD_FEED_URL: 'https://x.test/releases/feed.json', BOLD_TEAM_ID: 'ABCDE12345' },
      });
    } catch (e) {
      return String((e as { stderr: string }).stderr);
    }
  };
  const tail = ['--version', '0.0.1', '--site', '/nonexistent', '--yes'];
  assert.match(cli('deploy', ...tail), /deploy needs --ring beta/);
  assert.match(cli('deploy', '--ring', 'stable', ...tail), /changes only by promote/);
  assert.match(cli('promote', ...tail), /promote needs --proof/);
  assert.match(cli('publish', ...tail), /^usage/);
});

describe('release rings', { concurrency: 4 }, () => all.forEach((a) => one(...a)));
