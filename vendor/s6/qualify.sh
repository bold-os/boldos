#!/bin/bash
# vendor/s6/qualify.sh — the upgrade gate for the vendored skarnet stack.
#
# Any s6 / skalibs / execline version bump, or dropping patches/, must pass this before it ships.
# It builds the candidate from src/ (build.sh) into a TEMP dir — never into vendor/s6/out, which
# the live Bold execs from — then runs the stages below. Exit 0 only if every stage passes AND the
# negative control fails the way it must. Prints a PASS/FAIL table at the end.
#
#   vendor/s6/qualify.sh [--soak MIN] [--keep] [--no-integration]
#
#   1  hashes    SHA256SUMS verify; report the iopause backend the built skalibs picked
#   2  iopause   C harness against libskarnet.a: readable pipe has no IOPAUSE_EXCEPT (skalibs#10),
#                a real hangup is still readable/EOF
#   3  storms    s6-svscan scan dir, 2 dummy services: kill -9 storms, one kill -9 of s6-svscan,
#                a new s6-svscan over the orphans; restarts happen, never 2 copies, supervisors live
#   4  fdholder  restarts under load through s6-fdholder: 0 ECONNREFUSED
#   5  s6-log    n/s caps bound the disk under 20 MB of output; on a full 4 MB disk image s6-log does
#                not crash-loop, the service keeps serving, logging resumes once space returns
#   6  soak      (only with --soak MIN) restart/crash churn, RSS per minute, flags growth after warm-up
#   7  negative  the harness must FAIL on a simulated #10 backend; and while patches/ carries the
#                iopause patch, the UNPATCHED build (S6_SKIP_PATCHES=1) must FAIL stage 2 and its
#                s6-svscan must die on a control command. If a control passes, the gate is blind →
#                exit non-zero. (Patch dropped: the stock build must pass both instead.)
#   8  bold      boldos/tests/integration.sh with the release bold-sup ($CARGO_TARGET_DIR or target) on the candidate build
#
# Ports: 18811-18814 (dummies; refuses to run if any is busy). integration.sh uses 18701-18706;
# stage 8 waits up to 10 min for those to be free.
# Kills only processes whose cwd is inside its own temp dir. Never touches launchd or the live Bold.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
SOAK=0; KEEP=0; INTEG=1
while [ $# -gt 0 ]; do
  case "$1" in
    --soak) SOAK="${2:?--soak needs minutes}"; shift 2 ;;
    --keep) KEEP=1; shift ;;
    --no-integration) INTEG=0; shift ;;
    *) echo "usage: $0 [--soak MIN] [--keep] [--no-integration]" >&2; exit 2 ;;
  esac
done
PORTS=(18811 18812 18813 18814)
# /tmp, physical (lsof reports /private/tmp), short: unix socket paths must stay under 104 bytes.
T="$(cd "$(mktemp -d /tmp/s6q.XXXXXX)" && pwd -P)"
OUT="$T/out"; UNP="$T/out-unpatched"; B="$OUT/bin"
MNT="$T/mnt"; MOUNTED=0
START=$(date +%s)
RESULTS=(); GATE_FAIL=0

log() { printf '%s\n' "$*" | tee -a "$T/qualify.log"; }
until_t() { # until_t <timeout s> <cmd...>: poll every 0.2 s
  local end=$(( $(date +%s) + $1 )); shift
  while ! "$@" >/dev/null 2>&1; do [ "$(date +%s)" -ge "$end" ] && return 1; sleep 0.2; done
}
# Every pid whose cwd is under a dir: ours alone (svscan, supervisors, loggers, services, holder).
pids_under() { lsof -nP -d cwd -Fpn 2>/dev/null | awk -v t="$1/" '/^p/{p=substr($0,2)} /^n/{ if (index(substr($0,2)"/", t)==1) print p }' | sort -u; }
kill_under() { local p; p="$(pids_under "$1")"; [ -n "$p" ] && kill -9 $p 2>/dev/null; sleep 0.3; }
sup_count() { lsof -nP -a -c s6-superv -d cwd -Fn 2>/dev/null | grep -cx "n$1"; }
svpid() { "$B/s6-svstat" -o pid "$1" 2>/dev/null; }
serves() { nc -z 127.0.0.1 "$1"; }
listeners() { lsof -nP -iTCP:"$1" -sTCP:LISTEN -t 2>/dev/null | sort -u | wc -l | tr -d ' '; }
instances() { pgrep -f "$T/qhelper dummy $1\$" | wc -l | tr -d ' '; }

cleanup() {
  kill_under "$T"
  if [ "$MOUNTED" = 1 ]; then hdiutil detach "$MNT" -force >/dev/null 2>&1 || true; fi
  if [ "$KEEP" = 1 ] || [ "$GATE_FAIL" != 0 ]; then echo "temp dir kept: $T"; else rm -rf "$T"; fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# --- stage bookkeeping --------------------------------------------------------------------------
SF=0; NOTE=""
chk() { local what="$1"; shift; if "$@" >/dev/null 2>&1; then log "    ok   $what"; else log "    FAIL $what"; SF=1; fi; }
stage() { # stage <id> <name> <fn>
  local id="$1" name="$2" fn="$3" t0; t0=$(date +%s); SF=0; NOTE=""
  log ""; log "== stage $id: $name"
  "$fn"   # stages report through chk/SF only (SF: 0 pass, 1 fail, 2 skipped)
  local st=PASS
  case "$SF" in 1) st=FAIL; GATE_FAIL=1 ;; 2) st=SKIP ;; esac
  RESULTS+=("$id|$name|$st|$(( $(date +%s) - t0 ))s|$NOTE")
  log "   -> $st ${NOTE:+($NOTE)}"
}

# A scan dir service: mksvc <scan> <name> <run body> [log run body]
mksvc() {
  mkdir -p "$1/$2"; printf '#!/bin/sh\nexec 2>&1\n%s\n' "$3" > "$1/$2/run"; chmod +x "$1/$2/run"
  if [ -n "${4:-}" ]; then mkdir -p "$1/$2/log"; printf '#!/bin/sh\n%s\n' "$4" > "$1/$2/log/run"; chmod +x "$1/$2/log/run"; fi
}
svscan_start() { # svscan_start <scan> [bin]: runs s6-svscan with its cwd in the scan dir
  local bin="${2:-$B}"
  ( cd "$1" && PATH="$bin:$PATH" exec "$bin/s6-svscan" . ) >> "$1/../svscan.log" 2>&1 &
  echo $!; disown $! 2>/dev/null   # no "Killed: 9" job notice when a stage reaps it
}

for p in "${PORTS[@]}"; do
  if nc -z 127.0.0.1 "$p" 2>/dev/null; then echo "port $p is in use; refusing to run" >&2; exit 2; fi
done
cc -Wall -Wextra "$HERE/qualify/qhelper.c" -o "$T/qhelper" || { echo "qhelper.c did not compile" >&2; exit 2; }
log "== s6 upgrade gate · $(date) · temp $T"

# --- 1 ----------------------------------------------------------------------------------------
s1() {
  chk "SHA256SUMS verify" bash -c "cd '$HERE/src' && shasum -a 256 -c '$HERE/SHA256SUMS'"
  log "    building candidate (patched) into $OUT"
  if ! "$HERE/build.sh" "$OUT" > "$T/build.log" 2>&1; then tail -20 "$T/build.log"; SF=1; return; fi
  chk "build produced s6-supervise, s6-log, s6-fdholder-daemon, s6-svscan" \
    test -x "$B/s6-supervise" -a -x "$B/s6-log" -a -x "$B/s6-fdholder-daemon" -a -x "$B/s6-svscan"
  # Start the negative-control build now; stage 7 collects it.
  ( S6_SKIP_PATCHES=1 "$HERE/build.sh" "$UNP" > "$T/build-unpatched.log" 2>&1; echo $? > "$T/build-unpatched.rc" ) &
  cc -Wall -I"$OUT/include" "$HERE/qualify/iopause_harness.c" "$OUT/lib/libskarnet.a" -o "$T/harness" 2> "$T/harness-cc.log" \
    || { cat "$T/harness-cc.log"; SF=1; return; }
  local backend ppoll
  backend="$("$T/harness" | sed -n 's/^iopause_ backend: //p')"
  ppoll="$(sed -n 's/^ppoll: //p' "$OUT/lib/skalibs/sysdeps/sysdeps")"
  log "    iopause backend: $backend (sysdeps ppoll: $ppoll; $(uname -s))"
  NOTE="backend=$backend"
  chk "backend detected" test -n "$backend"
  if [ "$(uname -s)" = Darwin ] && [ "$backend" != select ]; then
    log "    NOTE: macOS no longer uses select(); re-check whether patches/ is still needed"
  fi
}

# --- 2 ----------------------------------------------------------------------------------------
s2() {
  "$T/harness" | tee -a "$T/qualify.log" > "$T/harness.out"
  chk "iopause harness passes on the candidate" grep -qx "HARNESS PASS" "$T/harness.out"
}

# s6-svscan repro for skalibs#10: does svscan survive a control command and a child exit?
# svscan_repro <bin dir> <dir> → 0 if it survived.
svscan_repro() {
  local bin="$1" d="$2" pid
  mkdir -p "$d/scan"; mksvc "$d/scan" brief 'sleep 1; exit 0'
  pid=$(svscan_start "$d/scan" "$bin")
  sleep 1.5
  ( cd "$d/scan" && "$bin/s6-svscanctl" -a . ) 2>/dev/null
  sleep 2.5   # the service has also exited (and been restarted) at least once by now
  local alive=1; kill -0 "$pid" 2>/dev/null || alive=0
  kill_under "$d"
  [ "$alive" = 1 ]
}

# --- 3 ----------------------------------------------------------------------------------------
s3() {
  local S="$T/s3/scan" a="$T/s3/scan/a" b="$T/s3/scan/b" restarts=0 dup=0 i old new
  mkdir -p "$S"
  mksvc "$S" a "PORT=${PORTS[0]} exec '$T/qhelper' dummy s3a"
  mksvc "$S" b "PORT=${PORTS[1]} exec '$T/qhelper' dummy s3b"
  local SV; SV=$(svscan_start "$S")
  chk "both services serve" until_t 15 bash -c "nc -z 127.0.0.1 ${PORTS[0]} && nc -z 127.0.0.1 ${PORTS[1]}"
  ( cd "$S" && "$B/s6-svscanctl" -a . )
  sleep 1
  chk "s6-svscan survives a control command (skalibs#10)" kill -0 "$SV"
  storm() { # storm <rounds>
    for i in $(seq 1 "$1"); do
      for s in a b; do
        old=$(svpid "$S/$s"); [ -n "$old" ] && [ "$old" -gt 0 ] && kill -9 "$old"
        if until_t 6 bash -c "p=\$('$B/s6-svstat' -o pid '$S/$s'); [ \"\$p\" -gt 0 ] && [ \"\$p\" != '$old' ]"; then
          restarts=$((restarts + 1))
        else log "    no restart of $s after kill -9 $old"; fi
      done
      until_t 5 bash -c "nc -z 127.0.0.1 ${PORTS[0]} && nc -z 127.0.0.1 ${PORTS[1]}"
      [ "$(instances s3a)" -gt 1 ] || [ "$(instances s3b)" -gt 1 ] && dup=$((dup + 1))
      [ "$(listeners "${PORTS[0]}")" -gt 1 ] || [ "$(listeners "${PORTS[1]}")" -gt 1 ] && dup=$((dup + 1))
    done
  }
  storm 6
  local SUPA SUPB; SUPA=$(sup_count "$a"); SUPB=$(sup_count "$b")
  log "    kill -9 s6-svscan $SV"
  kill -9 "$SV"; sleep 0.5
  chk "supervisors survive the scanner's death (1 each: $SUPA, $SUPB)" test "$(sup_count "$a")" = 1 -a "$(sup_count "$b")" = 1
  chk "services keep serving without a scanner" bash -c "nc -z 127.0.0.1 ${PORTS[0]} && nc -z 127.0.0.1 ${PORTS[1]}"
  storm 2   # orphaned supervisors still restart their services
  SV=$(svscan_start "$S")
  sleep 3
  storm 4
  chk "new s6-svscan over the live supervisors stays up" kill -0 "$SV"
  chk "still exactly one s6-supervise per service" test "$(sup_count "$a")" = 1 -a "$(sup_count "$b")" = 1
  chk "restarts after every kill -9 ($restarts/24)" test "$restarts" = 24
  chk "never a duplicate service instance ($dup duplicate sightings)" test "$dup" = 0
  chk "exactly one instance of each at the end" test "$(instances s3a)" = 1 -a "$(instances s3b)" = 1
  NOTE="$restarts restarts, $dup dups"
  kill_under "$T/s3"
}

# --- 4 ----------------------------------------------------------------------------------------
fdh_rules() { # fdh_rules <dir>
  local r="$1/rules" u; u=$(id -u)
  mkdir -p "$r/uid/$u/env" "$r/gid"; : > "$r/uid/$u/allow"
  echo '^tcp:' > "$r/uid/$u/env/S6_FDHOLDER_STORE_REGEX"
  echo '^tcp:' > "$r/uid/$u/env/S6_FDHOLDER_RETRIEVE_REGEX"
  echo 1 > "$r/uid/$u/env/S6_FDHOLDER_LIST"
}
fdh_setup() { # fdh_setup <dir> <port> <scan>: holder + a handover web service (down until stored)
  local d="$1" port="$2" S="$3"
  fdh_rules "$d"
  # relative socket path: every user of it runs with cwd $d (supervise's cwd is the svc dir → ../..)
  mksvc "$S" fdh "cd ../.. && exec '$B/s6-fdholder-daemon' -i rules f.sock"
  mksvc "$S" web "cd ../.. && exec '$B/s6-fdholder-retrieve' f.sock tcp:$port env LISTEN_FD=0 '$T/qhelper' server" \
    "exec '$B/s6-log' n2 s1000000 '$d/log-web'"
  touch "$S/web/down"
}
s4() {
  local d="$T/s4" S="$T/s4/scan" port="${PORTS[2]}"
  mkdir -p "$S"; fdh_setup "$d" "$port" "$S"
  svscan_start "$S" > /dev/null
  chk "s6-fdholder-daemon listens" until_t 10 test -S "$d/f.sock"
  ( cd "$d" && "$T/qhelper" bind-store f.sock "$port" "$B/s6-fdholder-store" ) \
    || { log "    bind-and-store failed"; SF=1; kill_under "$d"; return; }
  "$B/s6-svc" -u "$S/web"
  chk "web serves the held socket" until_t 10 serves "$port"
  ( cd "$d" && "$T/qhelper" load 12 "$port" > "$d/load.json" ) &
  local L=$!
  sleep 1.5
  for _ in 1 2 3 4; do "$B/s6-svc" -r "$S/web"; sleep 2.2; done
  wait "$L"
  local J; J="$(cat "$d/load.json")"; log "    load: $J"
  local ok refused fail pids
  ok=$(printf '%s' "$J" | sed -n 's/.*"ok":\([0-9]*\).*/\1/p')
  fail=$(printf '%s' "$J" | sed -n 's/.*"fail":\([0-9]*\).*/\1/p')
  refused=$(printf '%s' "$J" | sed -n 's/.*"ECONNREFUSED":\([0-9]*\).*/\1/p'); refused=${refused:-0}
  pids=$(printf '%s' "$J" | grep -o '"[0-9][0-9]*"' | wc -l | tr -d ' ')
  chk "0 ECONNREFUSED across 4 restarts ($refused refused, $fail failed of $((ok + fail)))" test "$refused" = 0
  chk "the restarts really happened ($pids serving pids >= 5)" test "$pids" -ge 5
  chk "load ran (>= 1000 ok)" test "$ok" -ge 1000
  NOTE="$ok ok, $refused refused, $fail failed"
  kill_under "$d"
}

# --- 5 ----------------------------------------------------------------------------------------
s5() {
  # 5a: caps. 20 MB through s6-log with n3 s100000: the dir must stay near (3+1) x 100 KB.
  local S="$T/s5/scan" L="$T/s5/caps"
  mkdir -p "$S"
  mksvc "$S" chatty "yes 0123456789abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789abcdefghij | head -c 20000000; echo DONE-MARK; exec sleep 100000" \
    "exec '$B/s6-log' n3 s100000 '$L'"
  svscan_start "$S" > /dev/null
  chk "20 MB of output reaches s6-log" until_t 60 bash -c "grep -qs DONE-MARK '$L'/*"
  local kb arch; kb=$(du -sk "$L" | cut -f1); arch=$(ls "$L" | grep -c '^@')
  log "    log dir after 20 MB: ${kb} KB, $arch archives"
  chk "disk bounded: ${kb} KB <= 450 KB" test "$kb" -le 450
  chk "rotation keeps at most n3 archives ($arch)" test "$arch" -ge 1 -a "$arch" -le 3
  kill_under "$T/s5"

  # 5b: near-full disk. A 4 MB HFS+ image, filled to the last block, holds the log dir.
  local img="$T/d.dmg" D="$T/s5b" S2="$T/s5b/scan" port="${PORTS[3]}"
  mkdir -p "$S2" "$MNT"
  hdiutil create -quiet -size 4m -fs HFS+ -volname s6q -layout NONE "$img" \
    && hdiutil attach -quiet -nobrowse -noverify -mountpoint "$MNT" "$img" && MOUNTED=1
  if [ "$MOUNTED" != 1 ]; then log "    hdiutil could not create/mount the image"; SF=1; return; fi
  mkdir -p "$MNT/log"
  mksvc "$S2" spam "PORT=$port LOG_EVERY_MS=2 LOG_BYTES=300 exec '$T/qhelper' dummy s5b" \
    "exec '$B/s6-log' n3 s200000 '$MNT/log'"
  svscan_start "$S2" > /dev/null
  chk "spam serves" until_t 10 serves "$port"
  dd if=/dev/zero of="$MNT/filler" bs=64k 2>/dev/null; sync
  log "    disk: $(df -k "$MNT" | awk 'NR==2{print $4 " KB free of " $2}')"
  local lp sp lt; lp=$(svpid "$S2/spam/log"); sp=$(svpid "$S2/spam")
  sleep 12
  chk "disk is full (<= 64 KB free)" test "$(df -k "$MNT" | awk 'NR==2{print $4}')" -le 64
  chk "s6-log did not crash-loop (pid $lp unchanged after 12 s full)" test "$(svpid "$S2/spam/log")" = "$lp"
  chk "service kept its pid ($sp) and keeps serving" bash -c "[ \"\$('$B/s6-svstat' -o pid '$S2/spam')\" = '$sp' ] && nc -z 127.0.0.1 $port"
  lt=$(tail -c 2000 "$MNT/log/current" | grep -o 'tick pid=[0-9]* [0-9]*' | tail -1 | awk '{print $3}')
  rm -f "$MNT/filler"; sync
  local T1; T1=$(( $(date +%s) * 1000 ))
  chk "logging resumes once space returns" until_t 20 bash -c "tail -c 3000 '$MNT/log/current' | grep -o 'tick pid=[0-9]* [0-9]*' | tail -1 | awk '{exit !(\$3 > $T1)}'"
  log "    last line stamped before the free: ${lt:-none}"
  chk "s6-log still the same pid after recovery" test "$(svpid "$S2/spam/log")" = "$lp"
  NOTE="caps ${kb}KB/$arch arch; full disk ok"
  kill_under "$D"
  hdiutil detach "$MNT" -force >/dev/null 2>&1 && MOUNTED=0
}

# --- 6 ----------------------------------------------------------------------------------------
rss_sample() { # rss_sample <dir> → "svscan supervise log fdholderd" KB sums
  local p; p="$(pids_under "$1" | tr '\n' ',' | sed 's/,$//')"
  [ -z "$p" ] && { echo "0 0 0 0"; return; }
  ps -o rss=,comm= -p "$p" | awk '{n=$2; sub(".*/","",n); s[n]+=$1} END {printf "%d %d %d %d\n", s["s6-svscan"], s["s6-supervise"], s["s6-log"], s["s6-fdholderd"]}'
}
s6soak() {
  if [ "$SOAK" -le 0 ]; then log "    skipped (pass --soak MIN)"; SF=2; NOTE="off"; return; fi
  local d="$T/s6" S="$T/s6/scan" port="${PORTS[2]}" end m=0 tick=0
  mkdir -p "$S"; fdh_setup "$d" "$port" "$S"
  mksvc "$S" crashy "PORT=${PORTS[0]} LOG_EVERY_MS=50 exec '$T/qhelper' dummy s6c" "exec '$B/s6-log' n2 s100000 '$d/log-crashy'"
  svscan_start "$S" > /dev/null
  until_t 10 test -S "$d/f.sock"
  ( cd "$d" && "$T/qhelper" bind-store f.sock "$port" "$B/s6-fdholder-store" )
  "$B/s6-svc" -u "$S/web"; until_t 10 serves "$port"
  local samples=() restarts=0 crashes=0
  end=$(( $(date +%s) + SOAK * 60 )); local next=$(date +%s)
  while [ "$(date +%s)" -lt "$end" ]; do
    if [ "$(date +%s)" -ge "$next" ]; then
      samples+=("$(rss_sample "$d")"); log "    minute $m: svscan supervise log fdholderd = ${samples[$m]} KB"
      m=$((m + 1)); next=$(( next + 60 ))
    fi
    "$B/s6-svc" -r "$S/web"; restarts=$((restarts + 1))
    tick=$((tick + 1)); if [ $((tick % 3)) = 0 ]; then kill -9 "$(svpid "$S/crashy")" 2>/dev/null && crashes=$((crashes + 1)); fi
    sleep 2
  done
  samples+=("$(rss_sample "$d")"); log "    end: ${samples[${#samples[@]}-1]} KB"
  local warm=$(( ${#samples[@]} > 3 ? 2 : 0 )) grew
  grew=$(printf '%s\n' "${samples[$warm]}" "${samples[${#samples[@]}-1]}" | awk 'NR==1{for(i=1;i<=4;i++)a[i]=$i} NR==2{for(i=1;i<=4;i++) if ($i-a[i] > 1024 && $i > a[i]*1.25) g=g" col"i"+"($i-a[i])"KB"} END{print g}')
  chk "no RSS growth after warm-up (sample $warm vs last)${grew:+:$grew}" test -z "$grew"
  NOTE="${SOAK} min, $restarts restarts, $crashes crashes"
  kill_under "$d"
}

# --- 7 ----------------------------------------------------------------------------------------
s7() {
  log "    waiting for the unpatched build"
  until_t 300 test -s "$T/build-unpatched.rc"
  if [ "$(cat "$T/build-unpatched.rc" 2>/dev/null)" != 0 ]; then tail -20 "$T/build-unpatched.log"; SF=1; NOTE="unpatched build failed"; return; fi
  chk "the negative control was built with S6_SKIP_PATCHES=1" grep -q S6_SKIP_PATCHES=1 "$T/build-unpatched.log"
  # (a) the harness itself must catch the bug: a simulated #10 backend has to FAIL it.
  "$T/harness" --simulate-10 > "$T/harness-sim.out"; local sr=$?
  chk "harness FAILS on a simulated #10 backend (exit $sr)" test "$sr" != 0
  cc -Wall -I"$UNP/include" "$HERE/qualify/iopause_harness.c" "$UNP/lib/libskarnet.a" -o "$T/harness-unpatched" \
    || { SF=1; return; }
  "$T/harness-unpatched" > "$T/harness-unpatched.out"; local hr=$?
  sed 's/^/      /' "$T/harness-unpatched.out" | grep -E 'FAIL|backend' | tee -a "$T/qualify.log"
  local u=dead p=dead
  svscan_repro "$UNP/bin" "$T/s7u" && u=alive
  log "    unpatched s6-svscan after s6-svscanctl -a + a child exit: $u"
  log "    svscan.log: $(tail -2 "$T/s7u/svscan.log" 2>/dev/null | tr '\n' ' ')"
  svscan_repro "$B" "$T/s7p" && p=alive
  chk "candidate s6-svscan survives the repro" test "$p" = alive
  if [ -f "$HERE/patches/skalibs-iopause-select-pollin.patch" ]; then
    # (b) the patch is carried, so the stock sources must still show the bug: proves stages 2+3 can see it.
    chk "stage 2 harness FAILS on the unpatched build (exit $hr)" test "$hr" != 0
    chk "unpatched s6-svscan dies (the #10 repro)" test "$u" = dead
  else
    # The patch was dropped: the stock build IS the candidate, so it must pass like stage 2 did.
    log "    patches/skalibs-iopause-select-pollin.patch is gone: expecting the stock build to be fixed"
    chk "stock harness passes (upstream carries the #10 fix)" test "$hr" = 0
    chk "stock s6-svscan survives the repro" test "$u" = alive
  fi
  NOTE="sim exit $sr; unpatched: harness exit $hr, svscan $u; candidate svscan $p"
}

# --- 8 ----------------------------------------------------------------------------------------
s8() {
  if [ "$INTEG" = 0 ]; then SF=2; NOTE="--no-integration"; return; fi
  local BOLD="${CARGO_TARGET_DIR:-$REPO/target}/release/bold-sup"
  if [ ! -x "$BOLD" ] && [ -x "$HOME/.cargo/bin/cargo" ]; then
    log "    building $BOLD"
    ( cd "$REPO" && PATH="$HOME/.cargo/bin:$PATH" cargo build --release --offline --locked -p boldos ) > "$T/cargo.log" 2>&1
  fi
  if [ ! -x "$BOLD" ]; then log "    no $BOLD"; SF=1; NOTE="no release bold-sup"; return; fi
  # integration.sh owns 18701-18706 and refuses to run while any is busy (another session's run):
  # wait for them rather than fail on a neighbour.
  if ! bash -c "! nc -z 127.0.0.1 18701 && ! nc -z 127.0.0.1 18702 && ! nc -z 127.0.0.1 18703 && ! nc -z 127.0.0.1 18704 && ! nc -z 127.0.0.1 18705 && ! nc -z 127.0.0.1 18706"; then log "    18701-18706 busy (another integration run?); waiting up to 10 min"; fi
  if ! until_t 600 bash -c "! nc -z 127.0.0.1 18701 && ! nc -z 127.0.0.1 18702 && ! nc -z 127.0.0.1 18703 && ! nc -z 127.0.0.1 18704 && ! nc -z 127.0.0.1 18705 && ! nc -z 127.0.0.1 18706"; then
    log "    ports still busy"; SF=1; NOTE="18701-18706 busy"; return
  fi
  BOLD_TEST_S6_BIN="$B" bash "$REPO/boldos/tests/integration.sh" "$BOLD" > "$T/integration.log" 2>&1; local rc=$?
  grep -E '^  FAIL|passed,' "$T/integration.log" | sed 's/^/    /' | tee -a "$T/qualify.log"
  chk "boldos integration.sh on the candidate build (exit $rc)" test "$rc" = 0
  NOTE="$(grep -E 'passed,' "$T/integration.log" | tail -1 | sed 's/^== //')"
}

stage 1 "hashes + iopause backend" s1
if [ "$GATE_FAIL" = 0 ]; then
  stage 2 "iopause harness (#10)" s2
  stage 3 "crash/kill storms" s3
  stage 4 "fdholder 0-refused" s4
  stage 5 "s6-log caps + full disk" s5
  stage 6 "soak" s6soak
  stage 7 "negative control" s7
  stage 8 "boldos integration" s8
fi

log ""
log "== s6 upgrade gate: $( [ "$GATE_FAIL" = 0 ] && echo PASS || echo FAIL ) in $(( $(date +%s) - START )) s"
printf '%-3s %-26s %-5s %-6s %s\n' "#" "stage" "res" "time" "notes" | tee -a "$T/qualify.log"
for r in "${RESULTS[@]}"; do
  IFS='|' read -r id name st secs note <<< "$r"
  printf '%-3s %-26s %-5s %-6s %s\n' "$id" "$name" "$st" "$secs" "$note" | tee -a "$T/qualify.log"
done
[ "$GATE_FAIL" = 0 ]
