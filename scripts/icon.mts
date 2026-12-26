#!/usr/bin/env node
// scripts/icon.mts: every BoldOS icon file, generated from the one source, assets/icon/appicon.svg.
//
//   node scripts/icon.mts                   write every output, then verify it
//   node scripts/icon.mts --check           verify only; exit 1 when an output is stale or wrong
//   node scripts/icon.mts --preview <dir>   also write the six macOS appearances and a contact sheet
//
// Needs rsvg-convert and ImageMagick (`brew install librsvg imagemagick`) and Xcode (ictool, actool). Without
// them `--check` prints a note and exits 0, unless BOLD_REQUIRE_ICON_TOOLS=1.
//
// Outputs (all committed, so cargo and build-pkg need none of these tools):
//   assets/icon/AppIcon.icon/                       an Icon Composer document. macOS 26+ draws it with its own
//                                                   edge and the Dark, Tinted and Clear appearances once actool
//                                                   compiles it into a bundle's Assets.car.
//   crates/bold-web/ui/static/favicon.svg           dashboard tab icon and header mark (the source, byte for byte)
//   crates/bold-web/ui/static/apple-touch-icon.png  180 px, opaque, full-bleed: iOS rounds it
//   scripts/release/pkg/background.png              Installer logo, bottom left (the Icon Composer render, light)
//   scripts/release/pkg/background-dark.png         the same in Dark mode (background-darkAqua)
//
// The source is the brick B as the owner gave it: it draws its own bevels, seams, shadow and shine. So the .icon
// adds no glass, shadow or highlight to the bricks (they would show twice); the system still draws its own mask and
// edge. Icon Composer reads no SVG filter or mask, so the three layers are 1024 px PNG renders of the source's three
// groups: letter, shadow, field.
//
// Dark keeps the orange-red field (the brand colour, as Mes keeps its green). Mono (Tinted, Clear) tints by
// brightness: there the field and the shadow are hidden (the shadow would glow), and the white bricks stay.
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const SRC = join(ROOT, 'assets/icon/appicon.svg');
const ICON = join(ROOT, 'assets/icon/AppIcon.icon');
const FAVICON = join(ROOT, 'crates/bold-web/ui/static/favicon.svg');
const TOUCH = join(ROOT, 'crates/bold-web/ui/static/apple-touch-icon.png');
const BG = { light: join(ROOT, 'scripts/release/pkg/background.png'), dark: join(ROOT, 'scripts/release/pkg/background-dark.png') };

/** The .icon layers, front to back; each is the source's <g> of that id. Mono hides the ones marked so. */
const LAYERS = [{ name: 'letter', id: 'letter', mono: true }, { name: 'shadow', id: 'shadow', mono: false }, { name: 'field', id: 'background', mono: false }];
const LAYER_FILES = LAYERS.map((l) => `${l.name}.png`);
/** Pixels of one side of a layer: Icon Composer's canvas. */
const CANVAS = 1024;
/** Installer art, in pixels at 2x (144 dpi): a 96 pt logo with a 24 pt margin, bottom left of a 144 pt square. */
const BG_CANVAS = 288, BG_LOGO = 192, BG_MARGIN = 48;

const argv = process.argv.slice(2);
const CHECK = argv.includes('--check');
const PREVIEW = argv.includes('--preview') ? argv[argv.indexOf('--preview') + 1] : null;
const rel = (p: string): string => relative(ROOT, p);
function die(m: string): never { console.error(`icon: ${m}`); process.exit(1); }

// ---- tools ------------------------------------------------------------------------------------------------------
const which = (c: string): string | null => {
  const r = spawnSync('/bin/sh', ['-c', `command -v "${c}"`], { encoding: 'utf8' });
  return r.status === 0 ? r.stdout.trim() : null;
};
const devDir = (): string | null => {
  if (process.env.DEVELOPER_DIR) return process.env.DEVELOPER_DIR;
  const r = spawnSync('xcode-select', ['-p'], { encoding: 'utf8' });
  return r.status === 0 ? r.stdout.trim() : null;
};
const dd = devDir();
const ICTOOL = dd ? join(dd, '../Applications/Icon Composer.app/Contents/Executables/ictool') : '';
const tools = { rsvg: which('rsvg-convert'), magick: which('magick'), ictool: existsSync(ICTOOL) ? ICTOOL : null, xcrun: which('xcrun') };
const missing = Object.entries(tools).filter(([, v]) => !v).map(([k]) => k);
if (missing.length) {
  const m = `missing ${missing.join(', ')} (brew install librsvg imagemagick; Xcode for ictool and actool)`;
  if (CHECK && process.env.BOLD_REQUIRE_ICON_TOOLS !== '1') { console.log(`icon: ${m}; the icon files are not re-checked`); process.exit(0); }
  die(m);
}
const SRGB = '/System/Library/ColorSync/Profiles/sRGB Profile.icc';

/** Run a tool. A captured stderr is printed on failure, never dropped. */
function sh(cmd: string, args: string[]): string {
  const r = spawnSync(cmd, args, { encoding: 'utf8', maxBuffer: 64 << 20 });
  if (r.status !== 0) die(`${cmd} ${args.join(' ')}\n  ${(r.stderr || r.stdout || String(r.error)).trim()}`);
  return r.stdout.trim();
}
const magick = (...a: string[]): string => sh(tools.magick!, a);

// ---- the source -------------------------------------------------------------------------------------------------
const source = readFileSync(SRC);
// The metadata block (C2PA provenance) speaks for the whole file as given, so a part does not carry it.
const svg = source.toString('utf8').replace(/<metadata>[\s\S]*?<\/metadata>/, '');
if (!/<svg\b[^>]*\bviewBox="0 0 1024 1024"/.test(svg)) die('appicon.svg: the viewBox must be 0 0 1024 1024');
const defsEnd = svg.indexOf('</defs>');
if (defsEnd < 0) die('appicon.svg: no <defs>');
const head = svg.slice(0, defsEnd + '</defs>'.length);
/** The source's <g id="...">, with the groups nested in it. */
function group(id: string): string {
  const from = svg.indexOf(`<g id="${id}"`, defsEnd);
  if (from < 0) die(`appicon.svg: no <g id="${id}">`);
  let depth = 0;
  for (const m of svg.slice(from).matchAll(/<g\b|<\/g>/g)) {
    depth += m[0] === '</g>' ? -1 : 1;
    if (depth === 0) return svg.slice(from, from + m.index + m[0].length);
  }
  return die(`appicon.svg: <g id="${id}"> does not close`);
}
const TILE_CLIP = ' clip-path="url(#tile)"';
const parts = Object.fromEntries(LAYERS.map((l) => [l.id, group(l.id)]));
if (!parts.background.includes(TILE_CLIP)) die('appicon.svg: <g id="background"> must carry the rounded corner as clip-path="url(#tile)"');
// Full-bleed: iOS and macOS cut their own corner.
parts.background = parts.background.replace(TILE_CLIP, '');
const drawing = (...ids: string[]): string => `${head}\n${ids.map((id) => parts[id]).join('\n')}\n</svg>\n`;
const fieldFill = svg.match(/<linearGradient id="bg"[\s\S]*?<stop offset="0\.5" stop-color="(#[0-9A-Fa-f]{6})"/)?.[1]
  ?? die('appicon.svg: the "bg" gradient has no stop at 0.5');

// ---- text outputs -----------------------------------------------------------------------------------------------
const srgb = (hex: string): string =>
  'srgb:' + [1, 3, 5].map((i) => (parseInt(hex.slice(i, i + 2), 16) / 255).toFixed(5)).join(',') + ',1.00000';
const iconJson = JSON.stringify({
  // Behind the field layer, so not seen; the middle of its gradient in case a renderer drops the layer.
  'fill-specializations': [{ value: { solid: srgb(fieldFill) } }, { appearance: 'dark', value: { solid: srgb(fieldFill) } }],
  groups: LAYERS.map((l) => ({
    name: l.name,
    layers: [{
      name: l.name, 'image-name': `${l.name}.png`, glass: false,
      ...(l.mono ? {} : { 'hidden-specializations': [{ appearance: 'tinted', value: true }] }),
    }],
    shadow: { kind: 'none', opacity: 0 },
    translucency: { enabled: false, value: 0 },
    lighting: 'individual',
    specular: false,
  })),
  'supported-platforms': { squares: 'shared' },
}, null, 2) + '\n';
const TEXT: [string, Buffer][] = [
  [join(ICON, 'icon.json'), Buffer.from(iconJson)],
  [FAVICON, source],
];

// ---- renders ----------------------------------------------------------------------------------------------------
const sha = (f: string): string => createHash('sha256').update(readFileSync(f)).digest('hex');
const tmp = mkdtempSync(join(tmpdir(), 'boldos-icon-'));
process.on('exit', () => rmSync(tmp, { recursive: true, force: true }));

/** Draw SVG text at a size. */
function renderSvg(text: string, size: number, dest: string): void {
  const f = `${dest}.svg`;
  writeFileSync(f, text);
  sh(tools.rsvg!, ['-w', String(size), '-h', String(size), '-o', dest, f]);
  rmSync(f);
}
/** The opaque, full-bleed square (apple-touch-icon). Flattened on black: a lost tile shows, not hides. */
function renderTouch(dest: string): void {
  renderSvg(drawing('background', 'shadow', 'letter'), 180, dest);
  magick(dest, '-background', 'black', '-alpha', 'remove', '-alpha', 'off', '-strip', dest);
}
/** One appearance as ictool draws it on macOS (the squircle, edge to edge), converted to sRGB. */
function renderIcon(icon: string, rendition: string, size: number, dest: string): void {
  const raw = join(tmp, `raw-${rendition}-${size}.png`);
  sh(tools.ictool!, [icon, '--export-image', '--output-file', raw, '--platform', 'macOS', '--rendition', rendition,
    '--width', String(size), '--height', String(size), '--scale', '1']);
  magick(raw, '-profile', SRGB, '-depth', '8', '-strip', `PNG32:${dest}`);
}
/** Installer art: the logo bottom left on a clear square, with a soft contact shadow, tagged 144 dpi (2x). */
function renderBackground(icon: string, rendition: string, dest: string): void {
  const body = join(tmp, `body-${rendition}.png`);
  renderIcon(icon, rendition, BG_LOGO, body);
  const top = BG_CANVAS - BG_MARGIN - BG_LOGO;
  magick('-size', `${BG_CANVAS}x${BG_CANVAS}`, 'xc:none', body, '-geometry', `+${BG_MARGIN}+${top}`, '-composite',
    '-geometry', '+0+0',
    '(', '+clone', '-channel', 'A', '-blur', '0x5', '-evaluate', 'multiply', '0.25', '+channel',
    '-fill', 'black', '-colorize', '100', '-roll', '+0+3', ')',
    // Not -strip: it drops pHYs, the 144 dpi that makes Installer draw it at 2x. Dates are left out so a
    // re-render of the same pixels writes the same bytes.
    '+swap', '-compose', 'Over', '-composite', '-define', 'png:exclude-chunk=date,time',
    '-units', 'PixelsPerInch', '-density', '144', `PNG32:${dest}`);
}
/** dpi as Installer reads it. PNG stores pixels per metre, so ImageMagick reports pixels per centimetre. */
const dpiOf = (p: string): number => {
  const [x, u] = magick('identify', '-format', '%x %U', p).split(' ');
  return u === 'PixelsPerCentimeter' ? Number(x) * 2.54 : Number(x);
};
/** Pixels that differ by more than 2%, as a share of the image. ictool draws on the GPU and another librsvg
 *  rounds a blur another way, so a re-render is compared with a tolerance. */
function differs(a: string, b: string): number {
  const r = spawnSync(tools.magick!, ['compare', '-metric', 'AE', '-fuzz', '2%', a, b, 'null:'], { encoding: 'utf8' });
  const n = parseFloat((r.stderr || '').trim());
  if (r.status === 2 || !Number.isFinite(n)) die(`magick compare ${rel(a)}: ${(r.stderr || '').trim()}`);
  const [w, h] = magick('identify', '-format', '%w %h', a).split(' ').map(Number);
  return n / (w * h);
}

/** Every render of the source alone: where it is committed, and how to draw it again. */
const RENDERS: { path: string; size: number; draw: (dest: string) => void }[] = [
  ...LAYERS.map((l) => ({
    path: join(ICON, 'Assets', `${l.name}.png`), size: CANVAS, draw: (dest: string): void => renderSvg(drawing(l.id), CANVAS, dest),
  })),
  { path: TOUCH, size: 180, draw: renderTouch },
];

let bad = 0;
const fail = (m: string): void => { console.error(`  ✗ ${m}`); bad++; };
const ok = (m: string): void => console.log(`  ✓ ${m}`);

// ---- write ------------------------------------------------------------------------------------------------------
if (!CHECK) {
  for (const [p, body] of TEXT) {
    const same = existsSync(p) && readFileSync(p).equals(body);
    if (!same) { mkdirSync(dirname(p), { recursive: true }); writeFileSync(p, body); }
    console.log(`  ${same ? '=' : '✎'} ${rel(p)}`);
  }
  // A layer the source no longer has must leave the .icon too.
  mkdirSync(join(ICON, 'Assets'), { recursive: true });
  for (const f of readdirSync(join(ICON, 'Assets'))) {
    if (!LAYER_FILES.includes(f)) { rmSync(join(ICON, 'Assets', f)); console.log(`  ✎ removed ${rel(join(ICON, 'Assets', f))}`); }
  }
  // The .icon layers go first: the Installer art is drawn from them. rsvg repeats itself byte for byte, so any
  // change in the source is written.
  for (const { path, draw } of RENDERS) {
    const fresh = join(tmp, `w-${basename(path)}`);
    draw(fresh);
    const same = existsSync(path) && sha(fresh) === sha(path);
    if (!same) writeFileSync(path, readFileSync(fresh));
    console.log(`  ${same ? '=' : '✎'} ${rel(path)}`);
  }
  // ictool draws on the GPU and need not repeat itself byte for byte, so its render replaces the committed one only
  // when the pixels changed: a re-run leaves the tree clean.
  for (const [kind, rendition] of [['light', 'Default'], ['dark', 'Dark']] as const) {
    const fresh = join(tmp, `w-bg-${kind}.png`);
    renderBackground(ICON, rendition, fresh);
    const same = existsSync(BG[kind]) && differs(fresh, BG[kind]) <= 0.002 && Math.round(dpiOf(BG[kind])) === 144;
    if (!same) writeFileSync(BG[kind], readFileSync(fresh));
    console.log(`  ${same ? '=' : '✎'} ${rel(BG[kind])}`);
  }
}

// ---- verify (always): read every output back --------------------------------------------------------------------
for (const [p, body] of TEXT) {
  if (!existsSync(p) || !readFileSync(p).equals(body)) fail(`${rel(p)} is stale: run node scripts/icon.mts`);
  else ok(`${rel(p)} matches appicon.svg`);
  if (readFileSync(p).includes(0)) fail(`${rel(p)} holds a NUL byte`);
}
const extra = existsSync(join(ICON, 'Assets')) ? readdirSync(join(ICON, 'Assets')).filter((f) => !LAYER_FILES.includes(f)) : [];
if (extra.length) fail(`AppIcon.icon/Assets has files the source does not: ${extra.join(', ')}`);

for (const { path, size, draw } of RENDERS) {
  const fresh = join(tmp, basename(path));
  draw(fresh);
  if (!existsSync(path)) { fail(`${rel(path)} is missing: run node scripts/icon.mts`); continue; }
  const [w, h] = magick('identify', '-format', '%w %h', path).split(' ');
  if (w !== String(size) || h !== String(size)) { fail(`${rel(path)}: ${w}x${h}, expected ${size}x${size}`); continue; }
  const share = differs(fresh, path);
  if (share > 0.002) fail(`${rel(path)}: ${(share * 100).toFixed(2)}% of pixels differ from a fresh render: run node scripts/icon.mts`);
  else ok(`${rel(path)}: ${size}x${size}, current`);
}
if (existsSync(TOUCH)) {
  // A malformed source renders as an empty tile at the right size; the white bricks must show, on an opaque field.
  const [alpha, brick, field] = magick(TOUCH, '-format', '%A %[fx:p{60,50}.b] %[fx:p{20,90}.b]', 'info:').split(' ');
  if (alpha !== 'False' && alpha !== 'Undefined') fail(`${rel(TOUCH)}: has alpha; iOS draws transparency black`);
  else if (Number(brick) < 0.8 || Number(field) > 0.4) fail(`${rel(TOUCH)}: no white brick on a red field: a blank render?`);
  else ok(`${rel(TOUCH)}: opaque, white bricks on the red field`);
}

for (const [kind, rendition] of [['light', 'Default'], ['dark', 'Dark']] as const) {
  const p = BG[kind];
  const fresh = join(tmp, `bg-${kind}.png`);
  renderBackground(ICON, rendition, fresh);
  if (!existsSync(p)) { fail(`${rel(p)} is missing: run node scripts/icon.mts`); continue; }
  const share = differs(fresh, p);
  const w = magick('identify', '-format', '%w', p);
  const dens = dpiOf(p).toFixed(1);
  // The logo is opaque just inside its left edge and clear beyond the margin, so a misplaced composite shows.
  const alpha = (x: number, y: number): number => Number(magick(p, '-format', `%[fx:p{${x},${y}}.a]`, 'info:'));
  const midY = BG_CANVAS - BG_MARGIN - BG_LOGO / 2;
  if (share > 0.002) fail(`${rel(p)}: ${(share * 100).toFixed(2)}% of pixels differ from a fresh render: run node scripts/icon.mts`);
  else if (Number(w) !== BG_CANVAS || Math.round(Number(dens)) !== 144) fail(`${rel(p)}: ${w} px at ${dens} dpi, expected ${BG_CANVAS} at 144`);
  else if (alpha(BG_MARGIN + 8, midY) < 0.99 || alpha(BG_MARGIN / 4, midY) > 0.05) fail(`${rel(p)}: logo misplaced`);
  else ok(`${rel(p)}: ${BG_CANVAS} px at 144 dpi, logo bottom left, current`);
}

// The .icon must compile the way a Mac bundle will use it: actool writes Assets.car (macOS 26+) and AppIcon.icns.
const car = join(tmp, 'car');
mkdirSync(car);
sh(tools.xcrun!, ['actool', '--compile', car, '--platform', 'macosx', '--minimum-deployment-target', '26.0',
  '--app-icon', 'AppIcon', '--output-partial-info-plist', join(car, 'partial.plist'), '--errors', '--warnings', ICON]);
const iconName = existsSync(join(car, 'partial.plist')) ? sh('plutil', ['-extract', 'CFBundleIconName', 'raw', join(car, 'partial.plist')]) : '';
if (!existsSync(join(car, 'Assets.car')) || !existsSync(join(car, 'AppIcon.icns')) || iconName !== 'AppIcon') fail('actool did not compile AppIcon.icon into Assets.car + AppIcon.icns');
else ok('AppIcon.icon compiles with actool (Assets.car + AppIcon.icns, CFBundleIconName AppIcon)');

// ---- preview ----------------------------------------------------------------------------------------------------
if (PREVIEW) {
  mkdirSync(PREVIEW, { recursive: true });
  const tiles: string[] = [];
  for (const r of ['Default', 'Dark', 'TintedLight', 'TintedDark', 'ClearLight', 'ClearDark']) {
    const p = join(PREVIEW, `icon-${r}.png`);
    renderIcon(ICON, r, 512, p);
    tiles.push(p);
  }
  const sheet = join(PREVIEW, 'sheet.png');
  magick('montage', '-font', '/System/Library/Fonts/Helvetica.ttc', '-pointsize', '18', ...tiles.flatMap((p) => ['-label', p.replace(/.*icon-|\.png$/g, ''), p]),
    '-tile', '3x2', '-geometry', '300x300+14+14', '-background', '#7a7a7a', sheet);
  ok(`preview: ${sheet} and ${tiles.length} appearances`);
}

if (bad) die(`${bad} problem(s)`);
console.log(CHECK ? 'icon: every icon file is current with assets/icon/appicon.svg' : 'icon: written and verified');
