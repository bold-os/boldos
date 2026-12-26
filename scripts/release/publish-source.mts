#!/usr/bin/env node
// scripts/release/publish-source.mts --out DIR [--message TEXT]: one commit of the public source, from HEAD of this repository.
//
// The public repository has a history of its own: the commits here name private Macs and people. So this copies the files of
// HEAD, never a commit. DIR becomes a git repository (or gets one more commit on top of its last one), and a file that is
// gone here goes there too. It pushes nothing and adds no remote.
//
// UNPUBLISHED stays out: design notes that were written for the owner. private-check.mts then reads every file that is left,
// with the private words of this Mac: no list of words, no public commit.
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, readdirSync, rmSync } from 'node:fs';
import { homedir } from 'node:os';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';

export const UNPUBLISHED = [
  'docs/plans', 'docs/history', 'docs/roadmap.md', 'docs/decisions.md', 'docs/app-move-vm-test.md', 'docs/door-b-run.md',
];
// GitHub's own no-reply address of the owner's account.
const WHO = ['-c', 'user.name=Andrew Schreiber', '-c', 'user.email=1892071+andrewschreiber@users.noreply.github.com', '-c', 'commit.gpgsign=false'];

export function publish(root: string, out: string, message: string): string {
  const git = (dir: string, ...args: string[]): string => execFileSync('git', ['-C', dir, ...args], { encoding: 'utf8', maxBuffer: 1 << 28 }).trim();
  const words = process.env.BOLD_PRIVATE_WORDS ?? join(homedir(), '.config/boldos-dev/private-words');
  if (!existsSync(words)) throw new Error(`no list of private words at ${words}: nothing published`);
  if (git(root, 'status', '--porcelain') !== '') throw new Error('this checkout is not clean: commit first');
  mkdirSync(out, { recursive: true });
  const there = readdirSync(out);
  if (there.length > 0 && !there.includes('.git')) throw new Error(`${out} has files and is not a git repository`);
  if (there.length === 0) git(out, 'init', '-q', '-b', 'main');
  // The same history in both would publish it: a public commit is never one of ours.
  const tip = there.length > 0 ? git(out, 'rev-parse', 'HEAD') : '';
  if (tip !== '' && git(root, 'cat-file', '--batch-check', '--batch-all-objects').includes(tip)) throw new Error(`${out} holds a commit of this repository`);
  for (const name of readdirSync(out)) if (name !== '.git') rmSync(join(out, name), { recursive: true });
  const tar = execFileSync('git', ['-C', root, 'archive', '--format=tar', 'HEAD', '--', '.', ...UNPUBLISHED.map((p) => `:!${p}`)], { maxBuffer: 1 << 30 });
  execFileSync('tar', ['-x', '-C', out], { input: tar });
  // -f: a file that is tracked here is published, also when an ignore rule names it.
  git(out, 'add', '-A', '-f');
  execFileSync(process.execPath, [join(root, 'scripts/private-check.mts'), out], { stdio: 'inherit', env: { ...process.env, BOLD_PRIVATE_WORDS: words } });
  git(out, ...WHO, 'commit', '-q', '-m', message);
  return git(out, 'rev-parse', '--short', 'HEAD');
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const { values } = parseArgs({ options: { out: { type: 'string' }, message: { type: 'string' } } });
  if (values.out === undefined) { console.error('usage: publish-source.mts --out DIR [--message TEXT]'); process.exit(64); }
  const root = join(import.meta.dirname, '../..');
  const commit = publish(root, resolve(values.out), values.message ?? 'BoldOS source');
  console.log(`publish-source: ${commit} in ${values.out}. Nothing is pushed.`);
}
