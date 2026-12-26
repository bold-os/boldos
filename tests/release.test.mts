// tests/release.test.mts: the release's go/no-go rules (scripts/release/release.mts): which gate a commit needs, and the poll that
// decides a deploy is live. Run by scripts/ci.sh (misc lane). The poll tests use a local server and a stand-in for bold-helperd.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createServer } from 'node:http';
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createHash } from 'node:crypto';
import { releaseNotes } from '../scripts/release/notes.mts';
import { decideGate, pollLive, releaseSource, sameCheckout, sourceLines, PIN_FILE } from '../scripts/release/release.mts';

test('gate: a record for HEAD skips the gate; a pin-only change on a gated base takes the narrow check', () => {
  const gated = new Set(['base']);
  const lookup = (r: string) => gated.has(r);
  const mk = (names: string[]) => decideGate({ ancestors: ['head', 'mid', 'base', 'old'], lookup, changed: () => names });
  assert.deepEqual(mk([PIN_FILE]), { mode: 'pin-only', base: 'base' });
  // A pin release writes its CHANGELOG.md section too; the section alone is no pin.
  assert.deepEqual(mk(['CHANGELOG.md', PIN_FILE]), { mode: 'pin-only', base: 'base' });
  assert.deepEqual(mk(['CHANGELOG.md']), { mode: 'full' });
  // Negative controls: any other file, or the pin plus another file, needs the full gate; no gated ancestor does too.
  assert.deepEqual(mk([PIN_FILE, 'crates/x.rs']), { mode: 'full' });
  assert.deepEqual(mk(['catalog/other.json']), { mode: 'full' });
  assert.deepEqual(decideGate({ ancestors: ['head', 'mid'], lookup, changed: () => [PIN_FILE] }), { mode: 'full' });
  gated.add('head');
  assert.deepEqual(mk(['crates/x.rs']), { mode: 'record', rev: 'head' });
});

const script = (name: string): string => new URL(`../scripts/release/${name}`, import.meta.url).pathname;

test('notes: a release needs its CHANGELOG.md section, and the section stops at the next version', () => {
  const log = 'intro\n\n## 0.2.0\n\nnew: x\n- Why: y\n\n## 0.1.0\n\nold: z\n';
  assert.equal(releaseNotes(log, '0.2.0'), 'new: x\n- Why: y');
  assert.equal(releaseNotes(log, '0.1.0'), 'old: z');
  assert.throws(() => releaseNotes(log, '0.3.0'), /no text under "## 0\.3\.0"/);
  assert.throws(() => releaseNotes('## 0.3.0\n\n## 0.2.0\nx\n', '0.3.0'), /no text under/);
  assert.throws(() => releaseNotes(`## 0.3.0\n${'é'.repeat(9000)}\n`, '0.3.0'), /18000 bytes, the most is 16384/);
  // The committed file: its newest section fits in the feed.
  const committed = readFileSync(new URL('../CHANGELOG.md', import.meta.url), 'utf8');
  releaseNotes(committed, /^## (\d+\.\d+\.\d+)$/m.exec(committed)?.[1] ?? 'none');

  // prepare refuses before it looks at the signing setup (empty here, so nothing is ever built).
  const prepare = (version: string): string => {
    try {
      execFileSync('node', [script('release.mts'), 'prepare', '--version', version], { encoding: 'utf8', stdio: 'pipe', env: { ...process.env, BOLD_SIGN_P12: '', BOLD_SIGN_APP: '' } });
      return '';
    } catch (e) {
      return String((e as { stderr: string }).stderr);
    }
  };
  assert.match(prepare('999.0.0'), /^release: CHANGELOG\.md has no text under "## 999\.0\.0"/);
  assert.match(prepare('0.4.1'), /no application identity/);
});

test('publish-layout puts the version\'s section in the feed; a version without one has no notes', () => {
  const dir = mkdtempSync(join(tmpdir(), 'relnotes-'));
  const release = join(dir, 'scripts/release');
  mkdirSync(release, { recursive: true });
  for (const f of ['publish-layout', 'notes.mts']) copyFileSync(script(f), join(release, f));
  writeFileSync(join(release, 'sign-feed'), 'echo sig > "$1.sig"\n');
  writeFileSync(join(dir, 'pkgutil'), '#!/bin/sh\nprintf "%s\\n" "Status: signed by a developer certificate issued by Apple" "1. Developer ID Installer: A (ABCDE12345)" "Notarization: trusted by the Apple notary service"\n');
  chmodSync(join(dir, 'pkgutil'), 0o755);
  const text = 'a: "quotes", a back\\slash, 100% and é\n- Why: `x`';
  writeFileSync(join(dir, 'CHANGELOG.md'), `## 1.2.3\n\n${text}\n`);
  const feed = (version: string): Record<string, unknown> => {
    writeFileSync(join(dir, `BoldOS-${version}.pkg`), 'pkg');
    execFileSync('sh', [join(release, 'publish-layout'), join(dir, `BoldOS-${version}.pkg`), '--out', join(dir, version)], { stdio: 'pipe', env: { ...process.env, PATH: `${dir}:${process.env.PATH}`, BOLD_TEAM_ID: 'ABCDE12345' } });
    return JSON.parse(readFileSync(join(dir, version, 'releases/feed.json'), 'utf8')).releases[0];
  };
  assert.equal(feed('1.2.3').notes, text);
  assert.deepEqual(Object.keys(feed('1.2.4')), ['version', 'url', 'sha256', 'size', 'published']);
});

test('source: main is good; a release branch needs a base on main, its own gate record and a push, and names each commit', () => {
  const dir = mkdtempSync(join(tmpdir(), 'relsrc-'));
  const work = join(dir, 'work');
  const git = (cwd: string, ...a: string[]): string =>
    execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.com', '-c', 'commit.gpgsign=false', ...a], { cwd, encoding: 'utf8', stdio: 'pipe' }).trim();
  const commit = (name: string): string => {
    writeFileSync(join(work, name), name);
    git(work, 'add', name);
    git(work, 'commit', '-q', '-m', `add ${name}`);
    return git(work, 'rev-parse', 'HEAD');
  };
  git(dir, 'init', '-q', '--bare', 'origin.git');
  git(dir, 'init', '-q', '-b', 'main', 'work');
  git(work, 'remote', 'add', 'origin', join(dir, 'origin.git'));
  const base = commit('base');
  git(work, 'push', '-q', 'origin', 'main');
  const tree = (rev: string): string => git(work, 'rev-parse', `${rev}^{tree}`);
  const records = new Set<string>();
  const look = (rev: string, t = tree(rev)) => releaseSource(work, rev, t, (r) => records.has(tree(r)));

  assert.deepEqual(look(base), { onMain: true, base, extra: [], problems: [] });
  git(work, 'checkout', '-q', '-b', 'rel');
  commit('fix');
  const head = commit('pin');
  // Each condition alone: no record, then not pushed, then good. A record for the parent's tree is not one for this tree.
  records.add(tree(`${head}^`));
  assert.deepEqual(look(head).problems.map((p) => p.slice(0, 14)), ['no gate record', 'no branch on o']);
  records.add(tree(head));
  assert.match(look(head).problems.join(), /^no branch on origin/);
  git(work, 'push', '-q', 'origin', `${head}^:refs/heads/rel`); // only its parent is on origin
  assert.match(look(head).problems.join(), /^no branch on origin/);
  git(work, 'push', '-q', 'origin', 'rel');
  const good = look(head);
  assert.deepEqual([good.onMain, good.base, good.problems], [false, base, []]);
  assert.deepEqual(good.extra.map((x) => x.replace(/^\w+ /, '')), ['add pin', 'add fix']);
  assert.match(sourceLines(good).join('\n'), /2 commit\(s\) NOT on main:\n.*add pin\n.*add fix/);
  assert.match(look(head, tree(base)).problems.join(), /another tree/);
  // A branch with no commit of main in its history.
  git(work, 'checkout', '-q', '--orphan', 'other');
  const orphan = commit('other');
  git(work, 'push', '-q', 'origin', 'other');
  records.add(tree(orphan));
  assert.deepEqual(look(orphan).problems, ['it did not branch from main']);
});

test('checkout: the same clean commit passes; an edit, a new file or another commit does not', () => {
  const dir = mkdtempSync(join(tmpdir(), 'relsame-'));
  const git = (...a: string[]): string =>
    execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.com', '-c', 'commit.gpgsign=false', ...a], { cwd: dir, encoding: 'utf8', stdio: 'pipe' }).trim();
  git('init', '-q', '-b', 'main');
  writeFileSync(join(dir, 'a'), '1');
  git('add', 'a');
  git('commit', '-q', '-m', 'a');
  const commit = git('rev-parse', 'HEAD');
  assert.equal(sameCheckout(dir, commit), true);
  writeFileSync(join(dir, 'a'), '2');
  assert.equal(sameCheckout(dir, commit), false);
  git('commit', '-q', '-a', '-m', 'b');
  assert.equal(sameCheckout(dir, commit), false);
  git('checkout', '-q', commit);
  assert.equal(sameCheckout(dir, commit), true);
  writeFileSync(join(dir, 'new'), '');
  assert.equal(sameCheckout(dir, commit), false);
});

// A stand-in for bold-helperd --check-feed FEED SIG TEAM: the sig must be "sig:" + sha256 of the feed (a mixed pair fails).
function fakeHelperd(dir: string): string {
  const p = join(dir, 'helperd');
  writeFileSync(p, '#!/bin/sh\n[ "$(cat "$3")" = "sig:$(shasum -a 256 "$2" | cut -d" " -f1)" ]\n');
  chmodSync(p, 0o755);
  return p;
}
const sha = (b: Buffer | string) => createHash('sha256').update(b).digest('hex');

async function serve(pairs: () => { feed: string; sig: string }, pkg: Buffer) {
  const srv = createServer((req, res) => {
    const p = pairs();
    if (req.url === '/feed.json') res.end(p.feed);
    else if (req.url === '/feed.json.sig') res.end(p.sig);
    else if (req.url === '/BoldOS-9.9.9.pkg') res.end(pkg);
    else { res.statusCode = 404; res.end(); }
  });
  await new Promise<void>((r) => srv.listen(0, '127.0.0.1', r));
  const port = (srv.address() as { port: number }).port;
  return { base: `http://127.0.0.1:${port}`, close: () => srv.close() };
}

test('poll: waits through a stale pair, then passes; a mixed pair never passes', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'reltest-'));
  const helperd = fakeHelperd(dir);
  const pkg = Buffer.from('pkg-bytes');
  const mkFeed = (gen: number, base: string) =>
    JSON.stringify({ generated_at: gen, releases: [{ version: '9.9.9', url: `${base}/BoldOS-9.9.9.pkg`, sha256: sha(pkg), size: pkg.length }] });
  let base = '';
  let hits = 0;
  const srv = await serve(() => {
    hits++;
    // Two polls (2 requests each) see the old feed; later polls see the new pair.
    const f = hits <= 4 ? mkFeed(1, base) : mkFeed(2, base);
    return { feed: f, sig: `sig:${sha(f)}` };
  }, pkg);
  base = srv.base;
  const o = { feedUrl: `${base}/feed.json`, expectGeneratedAt: 2, team: 'ABCDE12345', helperd, pkgSha: sha(pkg), pkgSize: pkg.length, intervalMs: 20, workDir: join(dir, 'w') };
  const ok = await pollLive({ ...o, deadlineMs: 5000 });
  assert.equal(ok.ok, true, ok.why);
  assert.ok(ok.attempts >= 2, `attempts ${ok.attempts}`);
  srv.close();

  // Negative control: the new feed with the old feed's signature is refused by the check, every time.
  const oldSig = `sig:${sha(mkFeed(1, 'x'))}`;
  const srv2 = await serve(() => ({ feed: mkFeed(2, base), sig: oldSig }), pkg);
  const bad = await pollLive({ ...o, feedUrl: `${srv2.base}/feed.json`, deadlineMs: 300 });
  assert.equal(bad.ok, false);
  assert.match(bad.why, /check-feed refused/);
  srv2.close();
});
