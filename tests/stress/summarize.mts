// tests/stress/summarize.mts: statistics for the stress probe's JSONL (tests/stress/probe.sh). Node 24, no dependencies.
//   node tests/stress/summarize.mts <stress-file.jsonl>...
// Per file: a table with, for each probe, n, p50, p99, p99.9, max (ms), bad exit codes, calls over the bound, and the
// LONGEST UNRESPONSIVE INTERVAL; then one verdict line and one "likely cause" line (from the snapshots that probe.sh
// wrote next to the file: <file minus .jsonl>.snaps/snap-*/cause.json). Exit 0 when every run passes, 1 otherwise.
//
// Longest unresponsive interval: the longest wall-clock span in which the probe had no answer within its bound.
//  - A slow call (ms over the bound) or a failed call (bad rc) counts its whole duration, from its start t0.
//  - Consecutive bad calls merge into one span (from the first start to the last end, the sleeps between included).
//  - A stall counts too: when the loop emitted nothing for longer than the sleep plus the bound (gap from the end of
//    one call to the start of the next, or from the run's first/last call start to the probe's first/last call), that gap
//    is a span, and it merges with the bad calls next to it.
// A line has t0 (epoch ms) since probe.sh got it; older files only have ts (whole seconds, the END of the call), then
// t0 is ts*1000 - ms. A line without ts and t0 (model_pull) gets statistics but no interval.
import { readFileSync, readdirSync, existsSync } from "node:fs";

export interface Call { probe: string; t0?: number; ms: number; rc: string; wantRc?: string }
export interface ProbeStats {
  probe: string; n: number; p50: number; p99: number; p999: number; max: number;
  badRc: number; over: number; bound: number; longestUnresponsiveMs: number;
}
export interface RunSummary { file: string; probes: ProbeStats[]; pass: boolean; cause: string }

export const SLEEP_MS = 1000;
const BOUNDS: Record<string, number> = { status: 2000, verify: 45000, web: 2000, svc_stop: 10000, offender_stop: 10000 };

export function boundOf(probe: string): number { return BOUNDS[probe] ?? 2000; }

export function rcOk(c: Call): boolean {
  if (c.wantRc !== undefined) return c.rc === c.wantRc;
  if (c.probe === "verify") return c.rc === "0" || c.rc === "2";
  if (c.probe === "web") return c.rc === "200";
  return c.rc === "0";
}

export function parseLines(text: string): Call[] {
  const calls: Call[] = [];
  for (const line of text.split("\n")) {
    if (!line.trim()) continue;
    let o: Record<string, unknown>;
    try { o = JSON.parse(line); } catch { continue; }
    if (typeof o.probe !== "string" || typeof o.ms !== "number") continue;
    let t0: number | undefined;
    if (typeof o.t0 === "number") t0 = o.t0;
    else if (typeof o.ts === "number") t0 = o.ts * 1000 - o.ms;
    calls.push({ probe: o.probe, t0, ms: o.ms, rc: String(o.rc), wantRc: o.want_rc === undefined ? undefined : String(o.want_rc) });
  }
  return calls;
}

// Nearest-rank percentile of an ascending array.
export function pct(sorted: number[], p: number): number {
  if (sorted.length === 0) return 0;
  return sorted[Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length - 1e-9) - 1))];
}

// The probes that run in a loop; any other (offender_stop, svc_stop, model_pull) is a one-shot call: silence around it is
// not a stall, only its own slow or failed calls count.
export const LOOP_PROBES = new Set(["web", "status", "verify"]);

export function longestUnresponsive(calls: Call[], bound: number, runStart: number, runEnd: number, loop = true): number {
  const timed = calls.filter((c) => c.t0 !== undefined).sort((a, b) => (a.t0 as number) - (b.t0 as number));
  if (timed.length === 0) return 0;
  const stall = loop ? SLEEP_MS + bound : Infinity;
  let best = 0;
  let cur: [number, number] | null = null;
  const close = () => { if (cur) best = Math.max(best, cur[1] - cur[0]); cur = null; };
  const extend = (a: number, b: number) => { if (cur) cur[1] = b; else cur = [a, b]; };
  let prevEnd = runStart;
  for (const c of timed) {
    const start = c.t0 as number;
    if (start - prevEnd > stall) extend(prevEnd, start);
    if (c.ms > bound || !rcOk(c)) extend(start, start + c.ms); else close();
    prevEnd = Math.max(prevEnd, start + c.ms);
  }
  if (runEnd - prevEnd > stall) extend(prevEnd, runEnd);
  close();
  return best;
}

export function summarize(calls: Call[]): ProbeStats[] {
  const timed = calls.filter((c) => c.t0 !== undefined);
  const runStart = timed.length ? Math.min(...timed.map((c) => c.t0 as number)) : 0;
  // The run ends when the last call STARTS (the loops stop starting calls at the deadline): a long last verify call
  // must not make the other probes look stalled.
  const runEnd = timed.length ? Math.max(...timed.map((c) => c.t0 as number)) : 0;
  const names = [...new Set(calls.map((c) => c.probe))];
  return names.map((probe) => {
    const mine = calls.filter((c) => c.probe === probe);
    const bound = boundOf(probe);
    const ms = mine.map((c) => c.ms).sort((a, b) => a - b);
    return {
      probe, n: mine.length, p50: pct(ms, 50), p99: pct(ms, 99), p999: pct(ms, 99.9), max: ms[ms.length - 1] ?? 0,
      badRc: mine.filter((c) => !rcOk(c)).length, over: mine.filter((c) => c.ms > bound).length, bound,
      longestUnresponsiveMs: longestUnresponsive(mine, bound, runStart, runEnd, LOOP_PROBES.has(probe)),
    };
  });
}

// "likely cause: X (confidence C, N snapshots)" from the snapshots' cause.json files. Unknown only wins when nothing
// else was found; the winner is the cause with the most snapshots, then the higher mean confidence.
export function causeLine(snapsDir: string): string {
  if (!existsSync(snapsDir)) return "likely cause: none (no snapshots: no probe call went over its bound)";
  const votes = new Map<string, number[]>();
  let total = 0;
  for (const d of readdirSync(snapsDir).filter((x) => x.startsWith("snap-")).sort()) {
    try {
      const j = JSON.parse(readFileSync(`${snapsDir}/${d}/cause.json`, "utf8"));
      if (typeof j.cause !== "string") continue;
      total++;
      (votes.get(j.cause) ?? votes.set(j.cause, []).get(j.cause) as number[]).push(Number(j.confidence) || 0);
    } catch { /* a snapshot with no cause.json is not counted */ }
  }
  if (total === 0) return "likely cause: none (no readable snapshots)";
  const known = [...votes].filter(([k]) => k !== "unknown");
  const pool = known.length ? known : [...votes];
  const mean = (a: number[]) => a.reduce((x, y) => x + y, 0) / a.length;
  pool.sort((a, b) => b[1].length - a[1].length || mean(b[1]) - mean(a[1]));
  const [cause, confs] = pool[0];
  const of = total === confs.length ? "" : ` of ${total}`;
  return `likely cause: ${cause} (confidence ${mean(confs).toFixed(2)}, ${confs.length}${of} snapshots)`;
}

export function summarizeFile(file: string): RunSummary {
  const probes = summarize(parseLines(readFileSync(file, "utf8")));
  const pass = probes.length > 0 && probes.every((p) => p.badRc === 0 && p.over === 0);
  return { file, probes, pass, cause: causeLine(file.replace(/\.jsonl$/, "") + ".snaps") };
}

export function render(r: RunSummary): string {
  const f = (x: number) => (x >= 100 ? x.toFixed(0) : x.toFixed(1));
  const rows = [["probe", "n", "p50", "p99", "p99.9", "max", "badrc", "over", "bound", "longest-unresponsive"]];
  for (const p of r.probes) {
    rows.push([p.probe, String(p.n), f(p.p50), f(p.p99), f(p.p999), f(p.max), String(p.badRc), String(p.over), String(p.bound), `${f(p.longestUnresponsiveMs)} ms`]);
  }
  const w = rows[0].map((_, i) => Math.max(...rows.map((row) => row[i].length)));
  const table = rows.map((row) => row.map((c, i) => (i === 0 ? c.padEnd(w[i]) : c.padStart(w[i]))).join("  ")).join("\n");
  const bad = r.probes.filter((p) => p.badRc > 0 || p.over > 0).map((p) => `${p.probe} (badrc ${p.badRc}, over ${p.over})`);
  const verdict = `${r.pass ? "PASS" : "FAIL"} ${r.file}: ${r.probes.length === 0 ? "no probe lines" : r.pass ? "every call within its bound, every rc ok" : bad.join(", ")}`;
  return `${r.file}  (ms)\n${table}\n${verdict}\n${r.cause}\n`;
}

if (import.meta.main) {
  const files = process.argv.slice(2);
  if (files.length === 0) { console.error("usage: node tests/stress/summarize.mts <stress-file.jsonl>..."); process.exit(2); }
  let ok = true;
  for (const file of files) {
    const r = summarizeFile(file);
    process.stdout.write(render(r) + "\n");
    ok = ok && r.pass;
  }
  process.exit(ok ? 0 : 1);
}
