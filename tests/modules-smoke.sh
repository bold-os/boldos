#!/bin/sh
# shellcheck disable=SC2154 # root and tmp are set by lib.sh
# Smoke tests for modules/. No root, no changes: verify reads, apply runs with --dry-run, and a
# fake pmset on PATH checks the parsing and the laptop rule. Run on a Mac: sh tests/modules-smoke.sh
set -u
. "$(dirname "$0")/lib.sh"
ok()   { printf 'ok   %s\n' "$1"; }
bad()  { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

# 1. Manifest keys that helperd does not require (tests/helperd-manifests.sh checks what it does require).
for d in "$root"/modules/*/; do
  m=$(basename "$d"); f="$d/module.toml"; [ -e "$f" ] || continue
  for k in summary presets platforms; do grep -q "^$k *=" "$f" || bad "$m: module.toml lacks $k"; done
  for sec in '\[grants\]' '\[footprint\]' '\[commands\]'; do grep -q "^$sec" "$f" || bad "$m: module.toml lacks $sec"; done
done
[ "$fails" = 0 ] && ok "manifests have the keys helperd does not require"

# 2. Regression: the AC block is read, not the Battery block (a laptop prints both).
mkdir -p "$tmp/bin"
cat > "$tmp/bin/pmset" <<'FAKE'
#!/bin/sh
case "$*" in
  "-g custom") printf 'Battery Power:\n sleep 1\n disksleep 10\nAC Power:\n sleep 0\n disksleep 5\n womp 1\n' ;;
  "-g cap") printf 'Capabilities for Battery Power:\n sleep\n disksleep\nCapabilities for AC Power:\n sleep\n disksleep\n womp\n' ;;
  "-g batt") printf "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t100%%; charged\n" ;;
  *) echo "fake pmset: unexpected: $*" >&2; exit 1 ;;
esac
FAKE
chmod +x "$tmp/bin/pmset"
got=$(PATH="$tmp/bin:$PATH" sh -c ". '$root/modules/lib/common.sh'; pmset_ac_value sleep")
[ "$got" = 0 ] && ok "pmset_ac_value reads the AC block" || bad "pmset_ac_value gave '$got', want 0"
PATH="$tmp/bin:$PATH" sh -c ". '$root/modules/lib/common.sh'; pmset_supported womp" && ok "pmset_supported finds womp" || bad "pmset_supported womp"
PATH="$tmp/bin:$PATH" sh -c ". '$root/modules/lib/common.sh'; pmset_supported hibernatemode" && bad "hibernatemode wrongly supported" || ok "pmset_supported skips an unlisted key"

# 3. A laptop plan uses -c and never -a.
out=$(PATH="$tmp/bin:$PATH" BOLD_STATE="$tmp/state" sh "$root/modules/power/apply.sh" --preset server --dry-run 2>&1)
case "$out" in *"scope=-c"*) ok "laptop scope is -c" ;; *) bad "laptop scope not -c: $out" ;; esac
case "$out" in *"pmset -a"*) bad "laptop plan contains -a" ;; *) ok "laptop plan never uses -a" ;; esac

# 4. verify prints one valid JSON object per line, with the six keys, on this Mac.
if [ "$(uname)" = Darwin ]; then
  for m in power boot; do
    BOLD_STATE="$tmp/state" sh "$root/modules/$m/verify.sh" --preset server > "$tmp/$m.out" 2>/dev/null
    n=0; badline=0
    while IFS= read -r l; do
      n=$((n + 1))
      printf '%s' "$l" | plutil -convert xml1 -o /dev/null - 2>/dev/null || badline=1
      for k in module check want got ok detail; do case "$l" in *"\"$k\":"*) ;; *) badline=1 ;; esac; done
    done < "$tmp/$m.out"
    [ "$n" -gt 0 ] && [ "$badline" = 0 ] && ok "$m verify: $n valid JSON lines" || bad "$m verify output malformed ($n lines)"
  done
fi
summary
