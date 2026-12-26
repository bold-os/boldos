// scripts/private-check.mts on a small repository: each kind is found, the examples are not, and no text is printed.
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';

test('it finds each kind, prints no text and passes the example names', () => {
  const dir = mkdtempSync(join(tmpdir(), 'private-check-'));
  try {
    const words = join(dir, 'words'), repo = join(dir, 'repo');
    writeFileSync(words, 'zebra-host\n');
    execFileSync('git', ['init', '-q', repo]);
    const run = (text: string) => {
      writeFileSync(join(repo, 'a.md'), text);
      execFileSync('git', ['-C', repo, 'add', 'a.md']);
      const r = spawnSync(process.execPath, [join(import.meta.dirname, '../scripts/private-check.mts'), repo], { encoding: 'utf8', env: { ...process.env, BOLD_PRIVATE_WORDS: words } });
      return { code: r.status, out: r.stdout + r.stderr };
    };
    // Built from parts, or this file would be a finding itself.
    const bad = ['-----BEGIN ' + 'PRIVATE KEY-----', 'ghp' + '_' + 'Ab1'.repeat(10), '/Users' + '/zoe/x', 'mac.' + 'tail9.ts.net', '100.' + '101.2.3', 'the Zebra-Host is down'];
    for (const line of bad) {
      const r = run(`fine\n${line}\n`);
      assert.equal(r.code, 1, line);
      assert.match(r.out, /a\.md:2/);
      assert.ok(!r.out.includes(line), 'the text is printed');
    }
    assert.equal(run('/Users/someone/x lab.tail1234.ts.net 100.64.0.1 192.168.1.5 zebra-hosts\n').code, 0);
  } finally { rmSync(dir, { recursive: true, force: true }); }
});
