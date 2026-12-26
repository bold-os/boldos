// scripts/release/notes.mts: the CHANGELOG.md section of one version, as the text that the signed feed carries in
// `notes` (docs/parts/update.md, "Release notes"). release.mts prepare checks it, publish-layout writes it.
//
//   node scripts/release/notes.mts X.Y.Z    prints the section as one JSON string
import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

// What helperd keeps of the notes (MAX_NOTES in crates/bold-helper-core/src/feed.rs). Helperds from before it kept them
// (0.1.95, 0.4.0) check only that `notes` is a string and that the whole feed is at most 1 MiB.
const MAX_NOTES = 16 * 1024;

// The lines under `## <version>`, up to the next version. Throws when there are none, or too many.
export function releaseNotes(changelog: string, version: string): string {
  const lines = changelog.split('\n');
  const start = lines.indexOf(`## ${version}`);
  const next = lines.findIndex((l, i) => i > start && l.startsWith('## '));
  const text = start < 0 ? '' : lines.slice(start + 1, next < 0 ? undefined : next).join('\n').trim();
  if (!text) throw new Error(`CHANGELOG.md has no text under "## ${version}": write the section before the release`);
  const size = Buffer.byteLength(text);
  if (size > MAX_NOTES) throw new Error(`CHANGELOG.md: "## ${version}" has ${size} bytes, the most is ${MAX_NOTES}`);
  return text;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    const changelog = readFileSync(new URL('../../CHANGELOG.md', import.meta.url), 'utf8');
    process.stdout.write(JSON.stringify(releaseNotes(changelog, process.argv[2] ?? '')));
  } catch (e) {
    console.error(`notes: ${e instanceof Error ? e.message : e}`);
    process.exit(1);
  }
}
