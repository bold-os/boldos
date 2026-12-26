// tests/stress/summarize.test.mts: node --test tests/stress/summarize.test.mts (Node 24, no dependencies).
// Fixtures in tests/stress/fixtures/. Each rule has a negative control: the same input with the feature removed
// gives another answer. The cause tests run snap.sh in SNAP_REPLAY mode (no capture, no root, nothing on the box).
import test from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { parseLines, summarize, causeLine, pct, longestUnresponsive } from "./summarize.mts";

const here = dirname(fileURLToPath(import.meta.url));
const load = (n: string) => parseLines(readFileSync(join(here, "fixtures", n), "utf8"));
const stat = (calls: ReturnType<typeof load>, p: string) => summarize(calls).find((s) => s.probe === p)!;

test("a good run passes: no bad rc, nothing over the bound, verify rc 2 is ok", () => {
  for (const s of summarize(load("ok.jsonl"))) {
    assert.equal(s.badRc, 0); assert.equal(s.over, 0); assert.equal(s.longestUnresponsiveMs, 0);
  }
});

test("slow calls merge and a stalled loop counts as an interval", () => {
  const s = stat(load("stall.jsonl"), "status");
  assert.equal(s.n, 6); assert.equal(s.over, 2); assert.equal(s.max, 3000);
  // 1001100..1007600 is 6500 ms (two merged slow calls); then nothing from 1008640 to 1020000 is 11360 ms.
  assert.equal(s.longestUnresponsiveMs, 11360);
});

test("negative control: without the stalled gap the longest interval is the merged slow calls (6500 ms)", () => {
  const status = load("stall.jsonl").filter((c) => c.probe === "status" && (c.t0 as number) < 1010000); // no stall, no tail
  assert.equal(longestUnresponsive(status, 2000, 1000000, 1008640), 6500);
});

test("negative control: slow calls with a good call between them do not merge", () => {
  const s = stat(load("split.jsonl"), "status");
  assert.equal(s.over, 2); assert.equal(s.longestUnresponsiveMs, 3500);
});

test("a failed call (web 000) counts, and the silence after it merges into the span", () => {
  const s = stat(load("stall.jsonl"), "web");
  assert.equal(s.badRc, 1); assert.equal(s.over, 0);
  assert.equal(s.longestUnresponsiveMs, 19000); // 1002000 -> 1021000
});

test("a long last verify call does not make web look stalled (negative control: web really stopped)", () => {
  const web = (t: number) => `{"probe":"web","t0":${t},"ms":10,"rc":"200"}`;
  const v = (t: number, ms: number) => `{"probe":"verify","t0":${t},"ms":${ms},"rc":0}`;
  const ok = [web(1000), web(2000), web(3000), v(1000, 100), v(3000, 40000)].join("\n");
  assert.equal(stat(parseLines(ok), "web").longestUnresponsiveMs, 0);
  const stopped = [web(1000), v(1000, 100), v(20000, 100)].join("\n"); // web emits nothing for 19 s
  assert.equal(stat(parseLines(stopped), "web").longestUnresponsiveMs, 19000 - 10);
});

test("verify rc 1 is bad, rc 2 is not (negative control on the rc rule)", () => {
  const mk = (rc: number) => parseLines(JSON.stringify({ probe: "verify", ts: 5, t0: 5000, ms: 10, rc }));
  assert.equal(stat(mk(2), "verify").badRc, 0);
  assert.equal(stat(mk(1), "verify").badRc, 1);
});

test("model_pull uses want_rc and has no interval", () => {
  const s = stat(load("pull.jsonl"), "model_pull");
  assert.equal(s.badRc, 0); assert.equal(s.longestUnresponsiveMs, 0);
  assert.equal(stat(parseLines('{"probe":"model_pull","ms":1,"rc":0,"want_rc":4}'), "model_pull").badRc, 1);
});

test("a line with only ts (an older file) gets t0 = ts*1000 - ms", () => {
  const [c] = parseLines('{"probe":"status","ts":100,"ms":3000,"rc":0}');
  assert.equal(c.t0, 97000);
});

test("percentiles are nearest-rank", () => {
  const a = Array.from({ length: 1000 }, (_, i) => i + 1);
  assert.equal(pct(a, 50), 500); assert.equal(pct(a, 99), 990); assert.equal(pct(a, 99.9), 999); assert.equal(pct([], 50), 0);
});

// ── likely cause: snap.sh in replay mode, from files shaped like the real captures.
const snapSh = join(here, "snap.sh");
function replay(over: Record<string, string>): { cause: string; confidence: number; dir: string } {
  const dir = mkdtempSync(join(tmpdir(), "snap-"));
  const f = { load: "1.0", press: "1", files: "20000", nproc: "500", swp1: "100", swp2: "100", freekb: "400000000", io: "1.5", cpu: "5", ...over };
  writeFileSync(join(dir, "sysctl.txt"), `vm.loadavg: { ${f.load} 1.0 1.0 }\nkern.memorystatus_vm_pressure_level: ${f.press}\nkern.num_files: ${f.files}\nkern.maxfiles: 491520\nkern.maxproc: 16000\n`);
  writeFileSync(join(dir, "vm_stat.1"), `Swapins:   ${f.swp1}.\n`);
  writeFileSync(join(dir, "vm_stat.2"), `Swapins:   ${f.swp2}.\n`);
  writeFileSync(join(dir, "df.txt"), `Filesystem 1024-blocks Used Available Capacity iused ifree %iused Mounted\n/dev/x 1948455240 1 ${f.freekb} 76% 1 1 0% /\n`);
  writeFileSync(join(dir, "nproc.txt"), `${f.nproc}\n`);
  writeFileSync(join(dir, "iostat.txt"), `   disk0\n KB/t tps MB/s\n 30.0 800 20.0\n 64.0 100 ${f.io}\n`);
  const rows = Array.from({ length: 15 }, (_, i) => `${100 + i}\t${f.cpu}\t10\t0\tuser\towner\tspin`).join("\n");
  writeFileSync(join(dir, "top-cpu.txt"), rows + "\n");
  writeFileSync(join(dir, "top-mem.txt"), rows + "\n");
  writeFileSync(join(dir, "top-pagein.txt"), rows + "\n");
  const out = execFileSync("sh", [snapSh, dir, "status"], { env: { ...process.env, SNAP_REPLAY: "1", SNAP_NCPU: "10" } }).toString();
  const j = JSON.parse(out);
  assert.deepEqual(JSON.parse(readFileSync(join(dir, "cause.json"), "utf8")), j);
  return { cause: j.cause, confidence: j.confidence, dir };
}

test("cause rules: each resource, and an idle box is unknown (negative control)", () => {
  assert.equal(replay({}).cause, "unknown");
  assert.equal(replay({ load: "60", cpu: "95" }).cause, "cpu");           // load 60 > 4*10 and 15 x 95% > 80% of 10 cores
  assert.equal(replay({ load: "60", cpu: "5" }).cause, "unknown");        // load alone is only 0.4: not enough
  assert.equal(replay({ press: "4", swp2: "500" }).cause, "memory");
  assert.equal(replay({ press: "1", swp2: "500" }).cause, "memory");      // swapins rising alone: 0.6, still a memory cause
  assert.equal(replay({ freekb: "500000" }).cause, "disk-full");          // under 1 GiB free
  assert.equal(replay({ io: "450" }).cause, "disk-io");
  assert.equal(replay({ files: "480000" }).cause, "fd");
  assert.equal(replay({ nproc: "15500" }).cause, "proc-table");
});

test("summarize prints the likely cause from the snapshots", () => {
  const root = mkdtempSync(join(tmpdir(), "run-"));
  for (const [i, over] of [{ load: "60", cpu: "95" }, { load: "70", cpu: "95" }, {}].entries()) {
    const r = replay(over);
    mkdirSync(join(root, `snap-${i}`));
    writeFileSync(join(root, `snap-${i}`, "cause.json"), readFileSync(join(r.dir, "cause.json")));
  }
  assert.match(causeLine(root), /^likely cause: cpu \(confidence 0\.\d\d, 2 of 3 snapshots\)$/);
  assert.match(causeLine(join(root, "missing")), /none/);
});

test("a one-shot probe (offender_stop) late in the run is not a stall; a slow one still counts", () => {
  const loop = Array.from({ length: 100 }, (_, i) => ({ probe: "status", ts: 0, t0: 1_000_000 + i * 1_500, ms: 50, rc: "0" }));
  const fast = summarize([...loop, { probe: "offender_stop", ts: 0, t0: 1_000_000 + 140_000, ms: 300, rc: "0" }]);
  assert.equal(fast.find((p) => p.probe === "offender_stop")?.longestUnresponsiveMs, 0);
  const slow = summarize([...loop, { probe: "offender_stop", ts: 0, t0: 1_000_000 + 140_000, ms: 12_000, rc: "0" }]);
  assert.equal(slow.find((p) => p.probe === "offender_stop")?.longestUnresponsiveMs, 12_000);
});
