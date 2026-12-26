// tests/structure.test.mts: scripts/structure.mts finds each fault it names, and an allowance that is no longer needed.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { check } from '../scripts/structure.mts';

function repo(files: Record<string, string>): string {
  const dir = mkdtempSync(join(tmpdir(), 'structure-'));
  mkdirSync(join(dir, 'crates/x/src'), { recursive: true });
  for (const [name, text] of Object.entries(files)) writeFileSync(join(dir, 'crates/x/src', name), text);
  return dir;
}

test('a ring of modules is a fault; an import that only a test or a comment has is not', () => {
  const b = 'pub fn b() {}\n';
  const a = 'use crate::b::b;\npub fn a() { b() }\n';
  const main = 'fn main() { a::a() }\n';
  assert.deepEqual(check(repo({ 'main.rs': main, 'a.rs': a, 'b.rs': b + '// crate::a\n#[cfg(test)]\nmod tests {\n    use crate::a;\n}\n' }), {}), []);
  const ring = repo({ 'main.rs': main, 'a.rs': a, 'b.rs': 'use crate::{a::a};\n' + b });
  assert.deepEqual(check(ring, {}), ['cycle crates/x: a b\n    a -> b\n    b -> a']);
  assert.deepEqual(check(ring, { 'cycle crates/x: a b': 'why' }), []);
});

test('a pub item that only a test names is a fault, and so is an allowance that finds nothing', () => {
  const dir = repo({ 'main.rs': 'fn main() {}\npub const LEFT: u8 = 1;\n#[cfg(test)]\nmod tests {\n    use super::LEFT;\n}\n' });
  assert.deepEqual(check(dir, {}), ['dead crates/x main::LEFT']);
  assert.deepEqual(check(dir, { 'dead crates/x main::LEFT': 'why', 'dead crates/x main::GONE': 'why' }), ['stale entry in ALLOWED: dead crates/x main::GONE']);
});
