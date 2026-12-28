// tests/platform-boundary.test.mts: scripts/platform-boundary.mts goes red on each thing it forbids.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { check, lower, numbers } from '../scripts/platform-boundary.mts';

function repo(files: Record<string, string>, list = ''): string {
  const dir = mkdtempSync(join(tmpdir(), 'boundary-'));
  for (const [name, text] of Object.entries({ ...files, 'scripts/platform-boundary.txt': `# head\n${list}` })) {
    mkdirSync(dirname(join(dir, name)), { recursive: true });
    writeFileSync(join(dir, name), text);
  }
  mkdirSync(join(dir, 'crates'), { recursive: true });
  return dir;
}
const call = 'fn a() { run("/bin/launchctl", "kickstart"); }\n';

test('a planted launchctl is a fault outside the boundary, and not inside it, in a comment or in a test', () => {
  assert.match(check(repo({ 'crates/x/src/a.rs': call }))[0], /^words crates\/x\/src\/a\.rs: 1 /);
  for (const path of ['crates/bold-sys/src/a.rs', 'crates/bold-host/src/a.rs', 'crates/x/src/macos/a.rs', 'crates/x/src/macos.rs', 'crates/x/src/tests.rs'])
    assert.deepEqual(check(repo({ [path]: call })), [], path);
  assert.deepEqual(check(repo({ 'crates/x/src/a.rs': '// launchctl\n#[cfg(test)]\nmod tests {\n    const A: &str = "launchctl";\n}\n' })), []);
});

test('a path, an account and a sysctl name of macOS count', () => {
  for (const s of ['"/Library/X"', '"/System/Volumes"', '"_boldsvc"', '"kern.boottime"', '"/usr/bin/open"'])
    assert.equal(check(repo({ 'crates/x/src/a.rs': `const A: &str = ${s};\n` })).length, 1, s);
});

test('the list may only fall, and --lower never raises it', () => {
  const same = repo({ 'crates/x/src/a.rs': call }, '1 crates/x/src/a.rs\n');
  assert.deepEqual(check(same), []);
  const fell = repo({ 'crates/x/src/a.rs': call, 'crates/x/src/b.rs': '' }, '3 crates/x/src/a.rs\n1 crates/x/src/b.rs\n');
  assert.equal(check(fell).length, 2);
  lower(fell);
  assert.deepEqual(check(fell), []);
  assert.equal(readFileSync(join(fell, 'scripts/platform-boundary.txt'), 'utf8'), '# head\n1 crates/x/src/a.rs\n');
  const rose = repo({ 'crates/x/src/a.rs': call + call }, '1 crates/x/src/a.rs\n');
  lower(rose);
  assert.equal(check(rose).length, 1);
});

test('a signal, an open flag and an errno as a number are faults everywhere', () => {
  for (const s of ['pub const SIGCONT: c_int = 19;', 'const O_NOFOLLOW: i32 = 0x0100;', 'const ELOOP: i32 = 62;',
    'fn f() { e.raw_os_error() == Some(10); }', 'fn f() { o.custom_flags(4); }', 'fn f() { sys::send_signal(pid, 9); }'])
    assert.equal(numbers(repo({ 'crates/bold-sys/src/a.rs': `${s}\n` })).length, 1, s);
  for (const s of ['pub const EXIT_PIPE: i32 = 141;', 'const EX_CONFIG: i32 = 78;', 'const EPISODES: usize = 5;', 'fn f() { sys::send_signal(pid, sys::SIGKILL); }'])
    assert.deepEqual(numbers(repo({ 'crates/x/src/a.rs': `${s}\n` })), [], s);
});
