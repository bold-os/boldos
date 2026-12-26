// scripts/release/rings.mts: the rules for the two feeds and for holds. Only decisions: it reads no network and writes nothing.
// release.mts applies them. docs/parts/update.md, "The beta feed, promote, holds and stop".

export type Ring = 'beta' | 'stable';

export type Feed = { generatedAt: number; expiresAt: number; version: string; url: string; sha256: string; size: number };

export function readFeed(text: string): Feed {
  const f = JSON.parse(text);
  const r = f.releases?.[0];
  if (f.format !== 'boldos.feed/1' || !r) throw new Error('not a boldos.feed/1 with a release');
  return { generatedAt: Number(f.generated_at), expiresAt: Number(f.expires_at), version: r.version, url: r.url, sha256: r.sha256, size: r.size };
}

// The stable feed is <base>/feed.json, the beta feed <base>/beta/feed.json. Every package is in <base>/, for both: the signed feed
// names the package's URL, and promote must not change one byte of the feed.
export const ringUrl = (stableUrl: string, ring: Ring): string =>
  ring === 'stable' ? stableUrl : stableUrl.replace(/feed\.json$/, 'beta/feed.json');
export const ringDir = (ring: Ring): string => (ring === 'stable' ? 'public/releases' : 'public/releases/beta');

// a is a higher version than b, as a Mac compares them.
export const higher = (a: string, b: string): boolean => {
  const [x, y] = [a, b].map((v) => v.split('.').map(Number));
  const i = x.findIndex((n, k) => n !== y[k]);
  return i >= 0 && x[i] > y[i];
};

// ---- holds

export type Hold = { fault: string; owner: string; ends: string; lifts: string; rings: Ring[] };
export const HOLDS_FILE = 'scripts/release/holds.json';
export const MAX_HOLD_DAYS = 7;

const DAY = 86_400_000;
const ISO = /^\d{4}-\d\d-\d\dT\d\d:\d\d(:\d\d)?(Z|[+-]\d\d:\d\d)$/;

// Which holds block a publish to `ring` now, and which have ended. A file that does not read right blocks: a typing error must not
// lift a hold. A hold more than MAX_HOLD_DAYS ahead does not read right: a hold with no real end is what this file replaces.
export function judgeHolds(text: string, ring: Ring, now: number): { blocks: Hold[]; ended: Hold[]; problems: string[] } {
  const out = { blocks: [] as Hold[], ended: [] as Hold[], problems: [] as string[] };
  let list: unknown;
  if (!text.trim()) {
    out.problems.push(`${HOLDS_FILE} is missing or empty on origin's main`);
    return out;
  }
  try {
    const d = JSON.parse(text);
    if (d?.format !== 'boldos.holds/1') throw new Error('format is not boldos.holds/1');
    list = d.holds;
    if (!Array.isArray(list)) throw new Error('holds is not a list');
  } catch (e) {
    out.problems.push(`${HOLDS_FILE}: ${e instanceof Error ? e.message : e}`);
    return out;
  }
  (list as Record<string, unknown>[]).forEach((h, i) => {
    const bad = (why: string): void => void out.problems.push(`${HOLDS_FILE}, hold ${i + 1}: ${why}`);
    for (const k of ['fault', 'owner', 'ends', 'lifts']) {
      if (typeof h?.[k] !== 'string' || !(h[k] as string).trim()) return bad(`no ${k}`);
    }
    const rings = h.rings;
    if (!Array.isArray(rings) || !rings.length || rings.some((r) => r !== 'beta' && r !== 'stable')) return bad('rings must list beta, stable or both');
    const ends = ISO.test(h.ends as string) ? Date.parse(h.ends as string) : NaN;
    if (Number.isNaN(ends)) return bad('ends must be a time with its zone, as 2026-12-24T09:00-05:00');
    if (ends > now + MAX_HOLD_DAYS * DAY) return bad(`it ends more than ${MAX_HOLD_DAYS} days from now`);
    const hold = h as unknown as Hold;
    if (ends <= now) out.ended.push(hold);
    else if (rings.includes(ring)) out.blocks.push(hold);
  });
  return out;
}
export const holdLine = (h: Hold): string => `${h.fault} (${h.owner}, ends ${h.ends}; lifted by: ${h.lifts})`;

// ---- the beta proof

export type Release = { version: string; generatedAt: number; payload: string };
export const MAX_PROOF_HOURS = 6;

// Did a Mac on the beta feed take this very release, commit it, and read the feed twice after that? `proof` is the output of
// scripts/release/beta-proof.sh. A version says nothing about the bytes: a package that a person staged is installed without a feed,
// and a release already on disk is not downloaded again. So `payload`, a hash over every file of the release, must be the package's.
export function judgeProof(proof: any, rel: Release, betaUrl: string, now: number): string[] {
  const no: string[] = [];
  if (proof?.format !== 'boldos.beta-proof/1') return ['not a boldos.beta-proof/1'];
  const age = (now - Date.parse(proof.read_at)) / 3_600_000;
  if (!(age > -0.1 && age <= MAX_PROOF_HOURS)) no.push(`it was read at ${proof.read_at}: it must be at most ${MAX_PROOF_HOURS} hours old`);
  if (proof.feed_url !== betaUrl) no.push(`the Mac reads ${proof.feed_url}, not ${betaUrl}`);
  const u = proof.status?.data?.update ?? {};
  const last = u.last ?? {};
  const committed = Date.parse(last.at);
  if (last.result !== 'committed' || last.to !== rel.version || u.installed !== rel.version || Number.isNaN(committed)) {
    no.push(`the Mac has not committed ${rel.version}: installed ${u.installed ?? '?'}, last switch to ${last.to ?? '?'} ${last.result ?? '?'}`);
    return no;
  }
  if (proof.payload !== rel.payload) no.push(`the files of ${rel.version} on the Mac are not the files in this package: that was another build`);
  if (proof.accepted?.generated_at !== rel.generatedAt) {
    no.push(`the Mac accepted the feed of ${proof.accepted?.generated_at}, not this release's (${rel.generatedAt})`);
  } else if (!(Date.parse(proof.accepted.accepted) <= committed)) {
    no.push(`the Mac committed ${rel.version} before it read this feed`);
  }
  // The last two checks after the commit, both good. An older good one does not make up for a later bad one.
  const after = ((proof.checks ?? []) as any[])
    .map((e) => ({ at: Date.parse(e.ts), state: e.data?.state }))
    .filter((e) => e.at > committed)
    .sort((a, b) => a.at - b.at)
    .slice(-2);
  const good = after.length === 2 && after.every((e) => e.state === 'current');
  if (!good) no.push(`two good feed checks after the commit are needed; seen: ${after.map((e) => e.state).join(', ') || 'none'}`);
  // The shortest check interval is one minute. Two checks closer than that are one person's `boldos update`, twice.
  else if (after[1].at - after[0].at < 45_000) no.push('the two feed checks are less than 45 s apart: let the Mac check by itself');
  return no;
}
