#!/bin/sh
# scripts/web-ui.sh: the dashboard page script (crates/bold-web/ui). Plain TypeScript, no runtime library. The
# only build dependency is the `typescript` compiler pinned in ui/package.json and ui/package-lock.json; it runs
# at release time only (no Node on the box). The output, ui/dist/app.js, is committed and embedded in bold-web.
#
#   scripts/web-ui.sh build   install the pinned compiler (npm ci, no install scripts) and write ui/dist/app.js
#   scripts/web-ui.sh check   compile into a temp dir and compare with the committed ui/dist/app.js (exit 1 on drift)
#
# Without node, `check` prints a note and exits 0, unless BOLD_REQUIRE_NODE=1 (then exit 1).
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
UI="$ROOT/crates/bold-web/ui"

have_node() { command -v node >/dev/null 2>&1 && command -v npm >/dev/null 2>&1; }

ensure_tsc() {
  # The pinned version, not any version: a folder that stays between runs can hold an older compiler.
  (cd "$UI" && node -e 'const v = (f) => JSON.parse(require("fs").readFileSync(f, "utf8"));
    process.exit(v("node_modules/typescript/package.json").version === v("package-lock.json").packages["node_modules/typescript"].version ? 0 : 1)') 2>/dev/null && return 0
  (cd "$UI" && npm ci --ignore-scripts --no-audit --no-fund >/dev/null)
}

compile_to() {  # <outdir>
  (cd "$UI" && node node_modules/typescript/bin/tsc -p tsconfig.json --outDir "$1")
}

case "${1:-}" in
  build)
    have_node || { echo "web-ui: node and npm are needed to build" >&2; exit 1; }
    ensure_tsc
    compile_to "$UI/dist"
    echo "web-ui: wrote crates/bold-web/ui/dist/app.js"
    ;;
  check)
    if ! have_node; then
      if [ "${BOLD_REQUIRE_NODE:-0}" = 1 ]; then echo "web-ui: node is required and missing" >&2; exit 1; fi
      echo "web-ui: no node here; the committed ui/dist/app.js is not re-checked"
      exit 0
    fi
    ensure_tsc
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/web-ui.XXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    compile_to "$tmp"
    if cmp -s "$tmp/app.js" "$UI/dist/app.js"; then
      echo "web-ui: ui/dist/app.js matches a fresh tsc build"
    else
      echo "web-ui: ui/dist/app.js differs from a fresh tsc build of ui/src; run scripts/web-ui.sh build and commit" >&2
      exit 1
    fi
    ;;
  *) echo "usage: scripts/web-ui.sh build|check" >&2; exit 64 ;;
esac
