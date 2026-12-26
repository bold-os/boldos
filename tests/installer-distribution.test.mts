// The Installer's own checks (scripts/release/pkg/distribution.xml.in), run with the numbers macOS gives them.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const FLOOR = 15;
const xml = readFileSync(new URL("../scripts/release/pkg/distribution.xml.in", import.meta.url), "utf8")
  .replaceAll("@MIN_FREE_GIB@", () => String(FLOOR))
  .replaceAll("@MIN_MACOS@", () => "26");
const script = xml
  .slice(xml.indexOf("<script>") + "<script>".length, xml.indexOf("</script>"))
  .replaceAll("&lt;", () => "<");

function volume(availableKilobytes: number | undefined): { ok: boolean; message: string } {
  const my = { target: { availableKilobytes }, result: { type: "", title: "", message: "" } };
  const ok = runInNewContext(`${script}; volumeCheck()`, { my, system: {} }) as boolean;
  return { ok, message: my.result.message };
}

test("a disk with less free space than the floor is refused, and the words name the floor", () => {
  // 12440600576: read in a macOS 27.3 VM with 11.6 GiB free (bytes). 12149024: the same space in kilobytes.
  for (const n of [12440600576, 12149024 + 4]) {
    const r = volume(n);
    assert.equal(r.ok, false, String(n));
    assert.match(r.message, /BoldOS needs 15 GB of free space/);
  }
});

test("a disk with room is never refused, in either unit", () => {
  const gib = [16, 60, 500, 3000, 7400];
  for (const g of gib) {
    assert.equal(volume(g * 1073741824).ok, true, `${g} GiB in bytes`);
    assert.equal(volume(g * 1048576 + 4).ok, true, `${g} GiB in kilobytes`);
  }
});

test("no number: the Installer goes on, and preinstall decides", () => {
  assert.equal(volume(undefined).ok, true);
});

test("the volume check is wired", () => {
  assert.match(xml, /<volume-check script="volumeCheck\(\)">/);
});
