#!/usr/bin/env node
// scripts/private-check.mts [repo]: fails when a tracked file holds data that does not belong in a public repository.
//
// Patterns: private keys, tokens, home folders, tailnet names and addresses. Private words (names of people and of their
// Macs) come from a file outside the repository, one regular expression per line, because a list in here would publish
// them: BOLD_PRIVATE_WORDS, else ~/.config/boldos-dev/private-words. With no such file it says so and checks the patterns.
// It prints only the kind and file:line, never the text. It reads the files as they are now, not the git history.
// The idea and most patterns: t3os, tests/private-check.sh (MIT). Run by scripts/ci.sh (host lane).
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';

const repo = process.argv[2] ?? join(import.meta.dirname, '..');
const PATTERNS: [string, RegExp][] = [
  ['private key', /-----BEGIN [A-Z ]*PRIVATE KEY-----/],
  ['token', /(?<![A-Za-z0-9])(gh[pousr]_(?!a{30})[A-Za-z0-9]{30}|github_pat_\w{30}|sk-(?!golden|proj-\w*(?:Value|MaskMe))[A-Za-z0-9_-]{24}|xox[abp]-\d|AKIA[0-9A-Z]{16}|tskey-[a-z]+-[A-Za-z0-9]{8})/],
  // Here and in the token line: the names that examples and tests use are left out. One letter is an example too.
  ['home folder', /\/Users\/(?!(someone|some|me|owner|admin|you|user|test|test-build|test-builder)\b)[a-z][a-z0-9._-]+/],
  ['tailnet name', /(?<![\w-])[a-z0-9-]+\.(?!tail1234\.)[a-z0-9-]+\.ts\.net\b/],
  ['tailnet address', /\b100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.(?!0\.)(?<!100\.100\.)(?!102\.103\b)\d{1,3}\.\d{1,3}\b/],
];
const list = process.env.BOLD_PRIVATE_WORDS ?? join(homedir(), '.config/boldos-dev/private-words');
const words = existsSync(list) ? readFileSync(list, 'utf8').split('\n').map((w) => w.trim()).filter(Boolean) : [];
for (const w of words) PATTERNS.push(['private word', new RegExp(`(?<![a-z0-9])(?:${w})(?![a-z0-9])`, 'i')]);

const files = execFileSync('git', ['-C', repo, 'ls-files', '-z', '--', '.', ':!vendor/boldos-crates/crates'], { encoding: 'utf8', maxBuffer: 1 << 26 });
let found = 0;
for (const file of files.split('\0').filter(Boolean)) {
  const path = join(repo, file);
  if (!existsSync(path)) continue; // deleted here, not committed yet
  const text = readFileSync(path, 'utf8');
  if (text.includes('\0')) continue; // a picture
  for (const [i, line] of text.split('\n').entries()) {
    for (const [kind, re] of PATTERNS) if (re.test(line)) { console.log(`${kind}: ${file}:${i + 1}`); found++; }
  }
}
if (found) { console.error(`private-check: ${found} line(s) to change before the source is public`); process.exit(1); }
console.log(`private-check: ok (${words.length ? `${words.length} private words` : `no private words: ${list} is not there`})`);
