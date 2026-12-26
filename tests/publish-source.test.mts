// The public copy: no private notes, no private history, no private words.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { publish } from '../scripts/release/publish-source.mts';

const git = (dir: string, ...a: string[]): string =>
  execFileSync('git', ['-C', dir, '-c', 'user.name=t', '-c', 'user.email=t@example.com', '-c', 'commit.gpgsign=false', ...a], { encoding: 'utf8' }).trim();

function repo(): { root: string; out: string; commit: (m: string) => void } {
  const top = mkdtempSync(join(tmpdir(), 'publish-'));
  const root = join(top, 'root');
  mkdirSync(join(root, 'docs/plans'), { recursive: true });
  mkdirSync(join(root, 'scripts'), { recursive: true });
  cpSync(join(import.meta.dirname, '../scripts/private-check.mts'), join(root, 'scripts/private-check.mts'));
  writeFileSync(join(root, 'README.md'), 'hello\n');
  writeFileSync(join(root, 'old.txt'), 'old\n');
  writeFileSync(join(root, 'docs/plans/x.md'), 'for zanzibar\n');
  writeFileSync(join(top, 'words'), 'zanzibar\n');
  process.env.BOLD_PRIVATE_WORDS = join(top, 'words');
  git(root, 'init', '-q', '-b', 'main');
  const commit = (m: string): void => { git(root, 'add', '-A'); git(root, 'commit', '-q', '-m', m); };
  commit('names zanzibar');
  return { root, out: join(top, 'out'), commit };
}

test('each publish is one new commit: notes stay out, a deleted file goes, no private commit comes along', () => {
  const { root, out, commit } = repo();
  publish(root, out, 'one');
  assert.equal(existsSync(join(out, 'docs/plans')), false);
  rmSync(join(root, 'old.txt')); commit('names zanzibar again');
  publish(root, out, 'two');
  assert.equal(git(out, 'log', '--format=%s'), 'two\none');
  assert.deepEqual(git(out, 'ls-files').split('\n'), ['README.md', 'scripts/private-check.mts']);
});

test('a private word in a published file stops it before the commit', () => {
  const { root, out, commit } = repo();
  writeFileSync(join(root, 'README.md'), 'hello zanzibar\n'); commit('x');
  assert.throws(() => publish(root, out, 'one'));
  assert.throws(() => git(out, 'rev-parse', 'HEAD'));
});

test('a clone of the private repository is refused as the target', () => {
  const { root, out } = repo();
  execFileSync('git', ['clone', '-q', root, out]);
  assert.throws(() => publish(root, out, 'one'), /holds a commit of this repository/);
  assert.equal(existsSync(join(out, 'README.md')), true);
});
