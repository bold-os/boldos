# The BoldOS app icon

`appicon.svg` is the one source, and it is the standard BoldOS logo: the brick B with bevels, shadow and shine.
`node scripts/icon.mts` writes every icon file from it and then reads each one back; `node scripts/icon.mts --check`
(also a `scripts/ci.sh` step) fails when one is stale. Do not edit a generated file by hand. To change the art,
replace `appicon.svg` and run the script. The script needs a 1024 viewBox, the groups `background` (with the rounded
corner as `clip-path="url(#tile)"`), `shadow` and `letter`, and a `bg` gradient with a stop at 0.5.

| Output | Used by |
|---|---|
| `AppIcon.icon/` | Icon Composer document: three PNG layers (letter, shadow, field). `scripts/release/build-pkg` compiles it with `xcrun actool` into `BoldOS.app`'s `Assets.car` + `AppIcon.icns` (`Info.plist.in` names `AppIcon`); that is the icon in Finder, the Dock, Launchpad, Spotlight and Login Items. The script runs the same compile to prove the document is valid. |
| `crates/bold-web/ui/static/favicon.svg` | dashboard tab icon and header mark (`/favicon.svg`): the source, byte for byte |
| `crates/bold-web/ui/static/apple-touch-icon.png` | dashboard on an iPhone home screen (`/apple-touch-icon.png`) |
| `scripts/release/pkg/background.png`, `background-dark.png` | the logo at the bottom left of the Installer window, light and Dark (`distribution.xml.in`) |

`node scripts/icon.mts --preview <dir>` also writes the six macOS appearances (Default, Dark, Tinted light and
dark, Clear light and dark) and a contact sheet.

## Decisions

- **2026-12-23, the brick B.** The owner gave two drawings of one letter and made the one that is not flat the
  standard logo. `appicon.svg` is that file, byte for byte, with its C2PA provenance block. The flat one is kept as
  `reference/boldos-brick-b-flat-2026-12-23.svg`; nothing uses it. The standard one reads well down to 16 px, so
  there is no second drawing for small sizes. boldos.co uses the same file.
- **No glass on the bricks.** The art draws its own bevels, shadow and shine, so Icon Composer's glass, shadow and
  highlight are off: with them on, the seams and the shadow got a second outline. macOS still draws its own mask and edge.
- **Dark keeps the orange-red field.** Tinted and Clear hide the field and the shadow (a shadow glows there) and show
  the white bricks alone.

Until 2026-12-23 the logo was the B window:

- **2026-12-10, the B window.** The owner pasted the art (`reference/boldos-b-window-2026-12-10.svg`, the paste
  minus its C2PA metadata block). `appicon.svg` uses it as given, minus the tile's corner radius: each renderer
  draws its own corner (the web icon uses the pasted 255/1121).
- **Glass settings are Mes's** (tuned by eye on Mes builds 118-120, 2026-11-14): dots and letter as two glass
  groups, neutral shadow 0.5 on the letter and 0.3 on the dots, lighting "individual", letter translucency 0.2,
  specular left at the system default.
- **Dark and Mono (Tinted, Clear) invert the letter.** Mono tints by brightness, so the black letter vanishes
  there, and in Dark it would vanish into the field. In both the letter turns light (#F5F5F7 on #1C1C1E in Dark,
  white in Mono) and the dots become holes of the field, so the letter still reads as a window.
