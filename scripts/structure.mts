#!/usr/bin/env node
// scripts/structure.mts: two faults of structure that the compiler does not report, in every crate's product code.
//
//   node scripts/structure.mts [repo]   exit 1 with the list when it finds one
//
//   cycle   modules of one crate that import each other in a ring: none can be read, tested or moved alone
//   dead    a `pub` item that no product code names: rustc warns only about private ones
//
// Both read the text, not the compiler's data. A `dead` item shares no word with other code, so a hit is sure, and an
// item whose name is also used elsewhere is missed. ALLOWED holds what stays, with the reason; an entry that finds
// nothing any more is an error too, so the list can only shrink. Run by scripts/ci.sh (misc lane).
import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

const ALLOWED: Record<string, string> = {
  'dead crates/bold-proto paths::': 'the shell scripts use these paths; tests/paths.rs compares them',
  'dead crates/bold-helperd server::reconciled': 'integration tests wait on it',
  'dead crates/bold-helperd switch::commit_stalled': 'integration tests wait on it',
};

type Fault = { key: string; text: string };

/** Rust text as [product, tests]: the `#[cfg(test)]` items are cut out by the indent of their closing brace. */
export function split(src: string): [string, string] {
  const lines = src.split('\n'), code: string[] = [], tests: string[] = [];
  for (let i = 0; i < lines.length;) {
    const indent = /^(\s*)#\[cfg\((?:all\()?test/.exec(lines[i])?.[1];
    if (indent === undefined) { code.push(lines[i++]); continue; }
    let end = i + 1;
    while (lines[end]?.trim().startsWith('#[')) end++;
    if (lines[end]?.trimEnd().endsWith('{')) while (end < lines.length && !lines[end].startsWith(indent + '}')) end++;
    tests.push(...lines.slice(i, end + 1));
    i = end + 1;
  }
  return [code.join('\n'), tests.join('\n')];
}

export const uncomment = (s: string) => s.replace(/\/\/.*/g, '');
export const isTestFile = (path: string) => /(^|\/)(tests?|testkit|[a-z_]+_tests?)(\/|\.rs$)/.test(path);

/** The product code of each crate: `crate/src/a/b.rs` as module `a::b`, without comments and tests. */
function crates(repo: string): Map<string, Map<string, string>> {
  const dirs = ['boldos', ...readdirSync(join(repo, 'crates')).sort().map(d => `crates/${d}`)];
  return new Map(dirs.filter(d => d !== 'crates/bold-fuzz' && existsSync(join(repo, d, 'src'))).map(dir => {
    const src = join(repo, dir, 'src');
    const files = (readdirSync(src, { recursive: true }) as string[]).filter(f => f.endsWith('.rs') && !isTestFile(f));
    return [dir, new Map(files.map(f =>
      [f.slice(0, -3).replaceAll('/', '::').replace(/::mod$/, ''), uncomment(split(readFileSync(join(src, f), 'utf8'))[0])]))];
  }));
}

/** The modules that `code` of module `me` names through crate::, super:: or self::. */
function imports(me: string, code: string, all: Map<string, string>): Set<string> {
  const out = new Set<string>();
  for (const [, root, body] of code.matchAll(/\b(crate|super|self)::(\{[^;]*?\}|[a-z_0-9]+(?:::[a-z_0-9]+)*)/g)) {
    const paths = body[0] === '{' ? [...body.matchAll(/(?:^\{|,)\s*([a-z_0-9]+(?:::[a-z_0-9]+)*)/g)].map(m => m[1]) : [body];
    const base = root === 'crate' ? [] : root === 'self' ? me.split('::') : me.split('::').slice(0, -1);
    for (const p of paths) {
      const parts = [...base, ...p.split('::')];
      while (parts.length && !all.has(parts.join('::'))) parts.pop();
      if (parts.length && parts.join('::') !== me) out.add(parts.join('::'));
    }
  }
  return out;
}

function cycles(crate: string, modules: Map<string, string>): Fault[] {
  const graph = new Map([...modules].map(([m, code]) => [m, imports(m, code, modules)]));
  const reach = new Map([...graph.keys()].map(m => {
    const seen = new Set<string>(), todo = [...graph.get(m)!];
    for (let n = todo.pop(); n; n = todo.pop()) if (!seen.has(n)) { seen.add(n); todo.push(...graph.get(n)!); }
    return [m, seen];
  }));
  const rings = new Set([...graph.keys()].filter(m => reach.get(m)!.has(m))
    .map(m => [...reach.get(m)!].filter(n => reach.get(n)!.has(m)).sort().join(' ')));
  return [...rings].map(r => ({ key: `cycle ${crate}: ${r}`, text: r.split(' ')
    .map(a => `    ${a} -> ${[...graph.get(a)!].filter(b => r.split(' ').includes(b)).join(' ')}`).join('\n') }));
}

function dead(all: Map<string, Map<string, string>>): Fault[] {
  const uses = new Map<string, number>(), defs = new Map<string, { n: number; where: string }>();
  for (const [crate, modules] of all) for (const [m, code] of modules) {
    for (const [w] of code.matchAll(/\b[A-Za-z_]\w*\b/g)) uses.set(w, (uses.get(w) ?? 0) + 1);
    for (const [, name] of code.matchAll(/^\s*pub(?:\([a-z ]+\))?\s+(?:const\s+|async\s+)?(?:fn|struct|enum|const|static|type|trait)\s+(\w+)/gm))
      defs.set(name, { n: (defs.get(name)?.n ?? 0) + 1, where: `${crate} ${m}::${name}` });
  }
  return [...defs].filter(([name, d]) => uses.get(name)! <= d.n).map(([, d]) => ({ key: `dead ${d.where}`, text: '' }));
}

/** Every fault that is not allowed, and every allowance that is not needed. */
export function check(repo: string, allowed: Record<string, string> = ALLOWED): string[] {
  const all = crates(repo);
  const faults = [...[...all].flatMap(([c, m]) => cycles(c, m)), ...dead(all)];
  // An allowance that ends with `::` is for the whole module.
  const covers = (k: string, f: Fault) => f.key === k || (k.endsWith('::') && f.key.startsWith(k));
  const list = Object.keys(allowed);
  return [
    ...faults.filter(f => !list.some(k => covers(k, f))).map(f => [f.key, f.text].filter(Boolean).join('\n')),
    ...list.filter(k => !faults.some(f => covers(k, f))).map(k => `stale entry in ALLOWED: ${k}`),
  ];
}

if (import.meta.main) {
  const bad = check(process.argv[2] ?? join(import.meta.dirname, '..'));
  for (const b of bad) console.log(b);
  console.log(bad.length ? `structure: ${bad.length} faults` : `structure: nothing new (${Object.keys(ALLOWED).length} allowed entries)`);
  process.exitCode = bad.length ? 1 : 0;
}
