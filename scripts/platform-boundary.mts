#!/usr/bin/env node
// scripts/platform-boundary.mts: macOS stays behind one boundary (docs/plans/2026-12-27-any-hardware.md, section 3.3).
//
//   node scripts/platform-boundary.mts [repo]            exit 1 with the list when a rule is broken
//   node scripts/platform-boundary.mts --lower [repo]    write lower counts to the list; it never raises one
//
//   words    macOS words in product code outside the boundary, counted per file. The counts are in
//            scripts/platform-boundary.txt and may only fall. A lower count fails too until the list is lowered, so
//            the list always says what is in the tree. Never raise a number: put the call behind the boundary.
//   number   a signal, open flag or errno written as a number. None is allowed, inside the boundary too: the code
//            compiles for another system and means something else there (SIGCONT, 19 on macOS, is SIGSTOP on Linux).
//
// Inside the boundary: `crates/bold-sys`, `crates/bold-host`, and a file or folder named `macos` or `darwin`.
// It reads the text, so a macOS fact with no word of the list is missed. Comments and tests do not count.
import { existsSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { isTestFile, split, uncomment } from './structure.mts';

const LIST = 'scripts/platform-boundary.txt';
const INSIDE = /^crates\/bold-(sys|host)\/|(^|\/)(macos|darwin)(\/|\.rs$)/;

const WORDS = new RegExp([
  String.raw`\b(?:launchctl|launchd|pmset|dscl|dseditgroup|diskutil|tmutil|mdutil|fdesetup|codesign|pkgutil|spctl|csrutil)`,
  String.raw`\b(?:sandbox-exec|taskpolicy|ioreg|osascript|sw_vers|networksetup|scutil|softwareupdate|plutil|xcrun|nvram|hdiutil|pfctl)\b`,
  String.raw`"(?:/usr/bin/|/usr/sbin/)(?:defaults|log|open|ditto|security|footprint|vmmap|heap|profiles|installer|stat|lsof)"`,
  String.raw`\bplists?\b`, String.raw`\bLaunch(?:Agent|Daemon)s?\b`,
  String.raw`\bLibrary/`, String.raw`"/System/`, String.raw`"/private/`, String.raw`"/Volumes\b`, String.raw`"/Applications\b`,
  String.raw`\b_bold[a-z]+\b`,
  String.raw`"(?:kern|hw|vm|machdep)\.[a-z_.]+"`,
].join('|'), 'g');

const NUMBERS = [
  /\bconst\s+(?:SIG[A-Z0-9]+|O_[A-Z]+|E[A-Z0-9]+)\s*:\s*(?:i32|u32|(?:\w+::)*c_int)\s*=\s*(?:0x)?\d\w*/g,
  /\braw_os_error\(\)\s*==\s*Some\(\s*\d+\s*\)/g,
  /\bcustom_flags\(\s*(?:0x)?\d\w*/g,
  /\bsend_signal\([^;]*?,\s*\d+\s*\)/g,
];

/** Each product source file with its text, comments and tests taken out. */
function sources(repo: string): Map<string, string> {
  const dirs = ['boldos', ...readdirSync(join(repo, 'crates')).sort().map((d) => `crates/${d}`)];
  const out = new Map<string, string>();
  for (const dir of dirs) {
    if (dir === 'crates/bold-fuzz' || !existsSync(join(repo, dir, 'src'))) continue;
    for (const f of (readdirSync(join(repo, dir, 'src'), { recursive: true }) as string[]).sort()) {
      if (!f.endsWith('.rs') || isTestFile(f)) continue;
      const path = `${dir}/src/${f}`;
      out.set(path, uncomment(split(readFileSync(join(repo, path), 'utf8'))[0]));
    }
  }
  return out;
}

export function count(repo: string): Map<string, number> {
  const out = new Map<string, number>();
  for (const [path, code] of sources(repo)) {
    const n = INSIDE.test(path) ? 0 : (code.match(WORDS)?.length ?? 0);
    if (n > 0) out.set(path, n);
  }
  return out;
}

export function numbers(repo: string): string[] {
  return [...sources(repo)].flatMap(([path, code]) =>
    NUMBERS.flatMap((re) => [...code.matchAll(re)].map((m) => `number ${path}: ${m[0]} (use the name from nix::libc or bold_sys)`)));
}

function readList(repo: string): Map<string, number> {
  const lines = readFileSync(join(repo, LIST), 'utf8').split('\n').filter((l) => l !== '' && !l.startsWith('#'));
  return new Map(lines.map((l) => {
    const m = /^(\d+) (\S+)$/.exec(l);
    if (!m) throw new Error(`${LIST}: not a line: ${l}`);
    return [m[2], Number(m[1])];
  }));
}

/** Every broken rule. */
export function check(repo: string): string[] {
  const now = count(repo), list = readList(repo);
  const bad = numbers(repo);
  for (const path of [...new Set([...now.keys(), ...list.keys()])].sort()) {
    const n = now.get(path) ?? 0, max = list.get(path) ?? 0;
    if (n > max) bad.push(`words ${path}: ${n} macOS words, the list allows ${max}. Put the new one behind the boundary`);
    if (n < max) bad.push(`lower ${path}: ${n} macOS words, the list says ${max}. Run: node scripts/platform-boundary.mts --lower`);
  }
  return bad;
}

/** Write the counts that fell. A count that rose, and a new file, stay as they were in the list. */
export function lower(repo: string): void {
  const now = count(repo), text = readFileSync(join(repo, LIST), 'utf8');
  const head = text.split('\n').filter((l) => l.startsWith('#'));
  const rows = [...readList(repo)].map(([p, max]) => [p, Math.min(max, now.get(p) ?? 0)] as const).filter(([, n]) => n > 0);
  writeFileSync(join(repo, LIST), [...head, ...rows.map(([p, n]) => `${n} ${p}`), ''].join('\n'));
}

if (import.meta.main) {
  const args = process.argv.slice(2), low = args[0] === '--lower';
  const repo = args[low ? 1 : 0] ?? join(import.meta.dirname, '..');
  if (low) lower(repo);
  const bad = check(repo);
  for (const b of bad) console.log(b);
  const left = [...readList(repo).values()].reduce((a, b) => a + b, 0);
  console.log(bad.length ? `platform-boundary: ${bad.length} faults` : `platform-boundary: ok (${left} macOS words left outside the boundary)`);
  process.exitCode = bad.length ? 1 : 0;
}
