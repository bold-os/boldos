#!/bin/sh
# scripts/modules-json.sh <modules-dir> <out-dir>
#
# Compile every module.toml under <modules-dir> to module.json in a copy of the tree at <out-dir>.
# The release build does this once, so no TOML parser runs as root: helperd reads only module.json
# (docs/history/architecture-v0.1.md section 6). The manifests use a small TOML subset: `key = value` lines (string, bool,
# integer, or a list of strings), `# comments`, and `[section]` headers. Nothing here runs a module script.
set -eu
[ $# -eq 2 ] || { echo "usage: $0 <modules-dir> <out-dir>" >&2; exit 64; }
src=$1; out=$2
[ -d "$src" ] || { echo "no such directory: $src" >&2; exit 64; }
mkdir -p "$out"
cp -R "$src/." "$out/"
for toml in "$out"/*/module.toml; do
  [ -e "$toml" ] || continue
  awk '
    function strip(line,   o, i, c, q) {      # drop comments and blanks that are outside quotes
      o = ""; q = 0
      for (i = 1; i <= length(line); i++) {
        c = substr(line, i, 1)
        if (c == "\"") q = !q
        if (!q && c == "#") break
        if (!q && (c == " " || c == "\t")) continue
        o = o c
      }
      return o
    }
    BEGIN { printf "{"; first = 1; insec = 0; bad = 0 }
    {
      l = strip($0); if (l == "") next
      if (l ~ /^\[[A-Za-z_]+\]$/) {
        if (insec) printf "}"
        printf "%s\"%s\":{", (first ? "" : ","), substr(l, 2, length(l) - 2)
        first = 0; insec = 1; secfirst = 1; next
      }
      eq = index(l, "=")
      if (!eq) { print "modules-json: cannot read line: " $0 > "/dev/stderr"; bad = 1; next }
      k = substr(l, 1, eq - 1); v = substr(l, eq + 1)
      if (insec) { printf "%s\"%s\":%s", (secfirst ? "" : ","), k, v; secfirst = 0 }
      else { printf "%s\"%s\":%s", (first ? "" : ","), k, v; first = 0 }
    }
    END { if (insec) printf "}"; print "}"; exit bad }
  ' "$toml" > "$(dirname "$toml")/module.json"
done
