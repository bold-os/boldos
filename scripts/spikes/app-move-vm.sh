#!/bin/sh
# scripts/spikes/app-move-vm.sh: the VM round of `boldos app isolate` (docs/app-move-vm-test.md holds the pass
# criteria, by the ids this script prints). FOR A THROWAWAY macOS VM ONLY: it refuses to run on a physical Mac.
#
# On the host, as yourself:
#   app-move-vm.sh lab-pkg --app-id "<Developer ID Application>" --installer-id "<Developer ID Installer>" --out DIR
#       compile and sign the lab package `labpool` (a server, two timers, a session row). It is never published.
#
# In the VM, as root on a terminal (ssh -tt, sudo), with the release under test installed and set up:
#   app-move-vm.sh prepare          part A: mark ollama as tested in this VM's catalogue, install it
#   app-move-vm.sh prepare --lab-pkg FILE --team TEAMID   part B: the lab package too
#   app-move-vm.sh before APP [quick|crash|soak|undo]     the checks that end with the app NOT moved (APP: ollama or
#       labpool), short ones first, the one most likely to spoil the VM last. With a word: only that group.
#   app-move-vm.sh hard-reset APP   start a move and reset the VM in its soak, with no sync
#   app-move-vm.sh after-reset APP  after that boot: the move was undone
#   app-move-vm.sh move APP         the move that must pass
#   app-move-vm.sh boot-check APP login|nologin   after a reboot: the rows run as the pool user
#   app-move-vm.sh remove APP       remove a moved app: the kept data goes back
#   app-move-vm.sh report           each criterion's last result. Every one of ollama PASS: PART A PASSED. Of labpool:
#       PART B PASSED. Both: ROUND PASSED. Exit 0 when a part passed and the other one has no FAIL.
#
# Exit: 0 every check of the call passed, 1 a check failed, 64 usage, 69 something is missing, 77 not root or not a VM.
set -u

LAB=/var/boldos-movelab                       # root, 0700: results.tsv and the evidence of each check
RES=$LAB/results.tsv
AS="/Library/Application Support/BoldOS"
CUR=/Library/BoldOS/current
SUP=/Library/BoldOS/bin/bold-sup
APPS_STATE=/var/boldos-apps
HELPERD=co.boldos.helperd
NOGROUP=4294967294                            # gid -2, the pool users' group
SOAK=120
APPS="ollama labpool"
# Every criterion of the round. `report` wants a PASS for each, for each app.
WANT="refuse-untested refuse-stopped refuse-foreign user-none user-gone crash-stopped crash-data crash-registry crash-soak
late-failure undo-blocked undo-retries owner-back reset-undone move-ok soak-120 uid-rows uid-children groups directory
data-owner logs-root lifeboat verify-green again boot-nologin boot-login remove-back"
WANT_LAB="uid-timers session-owner hub-to-cell acl-back"   # only labpool has timers and session data

me=app-move-vm.sh
die() { _c=$1; shift; echo "$me: $*" >&2; exit "$_c"; }
usage() { sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 64; }

BAD=0
# result ID PASS|FAIL|INFO TEXT: one line on the terminal and in results.tsv.
result() {
  printf '%s\t%s\t%s\t%s\t%s\n' "$(date +%s)" "${APP:--}" "$1" "$2" "$3" >> "$RES"
  printf '%-4s %-8s %-15s %s\n' "$2" "${APP:--}" "$1" "$3"
  [ "$2" != FAIL ] || BAD=1
}
# judge ID TEXT: PASS when $WHY is empty, else FAIL with it. Then $WHY is empty again.
WHY=""
no() { WHY="$WHY${WHY:+; }$*"; }
judge() { if [ -z "$WHY" ]; then result "$1" PASS "$2"; else result "$1" FAIL "$WHY"; fi; WHY=""; }

# --- the host part -----------------------------------------------------------------------------------------------
lab_pkg() {
  _app="" _inst="" _out=""
  while [ $# -gt 0 ]; do
    [ $# -ge 2 ] || usage
    case $1 in --app-id) _app=$2 ;; --installer-id) _inst=$2 ;; --out) _out=$2 ;; *) usage ;; esac
    shift 2
  done
  [ -n "$_app" ] && [ -n "$_inst" ] && [ -n "$_out" ] || usage
  _src=$(cd "$(dirname "$0")/app-move-lab" && pwd) || die 69 "no app-move-lab beside this script"
  _t=$(mktemp -d) || die 69 "no temp dir"
  mkdir -p "$_t/root/bin" "$_out"
  cc -O1 -Wall -Wextra -o "$_t/root/bin/labrow" "$_src/labrow.c" || die 69 "cc failed"
  cp "$_src/boldos.json" "$_t/root/boldos.json"
  codesign --force --options runtime --timestamp=none --sign "$_app" "$_t/root/bin/labrow" || die 1 "codesign failed"
  pkgbuild --quiet --root "$_t/root" --identifier co.boldos.lab.labpool --version 1 --install-location /Library/labpool \
    --sign "$_inst" "$_out/labpool.pkg" || die 1 "pkgbuild failed"
  cp "$_src/app.json" "$_out/app.json"
  pkgutil --check-signature "$_out/labpool.pkg" | sed -n '1,6p'
  echo "wrote $_out/labpool.pkg and $_out/app.json"
}

# The CLI acts for a person only when its stdin and stderr are a terminal. The checks send stderr to files and start some
# moves in the background (stdin is then /dev/null), so each call gets the terminal here; its messages show there.
boldos() { /usr/local/bin/boldos "$@" < /dev/tty 2> /dev/tty; }

# --- facts, read without helperd's opinion -----------------------------------------------------------------------
receipt() { echo "$AS/receipts/app-$APP.json"; }
journal() { echo "$AS/apps/$APP.upgrade-open.json"; }
data() { echo "$AS/data/apps/$APP"; }
frag() { case $1 in main) echo "$AS/registry/registry.d/app-$APP.json" ;; apps) find "$AS/registry" -path "*apps.d/app-$APP.json" 2>/dev/null | head -1 ;; esac; }
svc_uid() { id -u _boldsvc; }
owner_uid() { plutil -extract ProgramArguments json -o - "/Library/LaunchDaemons/$HELPERD.plist" | jq -r '.[index("--owner-uid")+1]'; }
pool_uid() { jq -r '.user.uid // empty' "$(receipt)"; }
pool_name() { jq -r '.user.name // empty' "$(receipt)"; }
comp_dir() { echo "/Library/BoldOS/components/$(jq -r '.component.name // empty' "$(receipt)")"; }
sup_status() { # main|apps
  case $1 in
    main) (cd / && sudo -u _boldsvc "$SUP" status --json --namespace co.boldos --tree bold --state /var/boldos/sup --root /var/boldos) ;;
    apps) (cd / && "$SUP" status --json --namespace co.boldos --tree apps --state "$APPS_STATE" --root "$APPS_STATE") ;;
  esac 2>/dev/null
}
# rows main|apps: "<row> <kind> <pid or ->" for each row of the app that this tree's supervisor has.
rows() { sup_status "$1" | jq -r --arg a "$APP" '[.. | objects | select(has("pid") and has("id") and has("kind"))
  | select(.id == $a or ((.id | tostring) | startswith($a + "-")))] | unique_by(.id)[] | "\(.id) \(.kind) \(.pid // "-")"'; }
uid_of() { ps -o uid= -p "$1" 2>/dev/null | tr -d ' '; }
helperd_pid() { launchctl print "system/$HELPERD" 2>/dev/null | awk '$1=="pid" && $2=="=" {print $3; exit}'; }
move_open() { [ -e "$(journal)" ]; }
# until_ok SECONDS CMD...: true as soon as CMD is; false after SECONDS.
until_ok() {
  _end=$(( $(date +%s) + $1 )); shift
  while ! "$@"; do [ "$(date +%s)" -lt "$_end" ] || return 1; sleep 1; done
}
no_journal() { ! move_open; }
helper_up() { boldos status --json >/dev/null 2>&1; }
in_soak() { grep -q '"phase" *: *"soak"' "$(journal)" 2>/dev/null; }

# state: where the app is. The same text before and after an undone move, but for the user (a failed move keeps it).
state() {
  jq -S 'del(.user)' "$(receipt)"
  for _t in main apps; do
    _f=$(frag $_t)
    if [ -n "$_f" ] && [ -f "$_f" ]; then echo "$_t fragment:"; jq -S . "$_f"; else echo "$_t fragment: none"; fi
    echo "$_t rows:"; rows $_t | cut -d' ' -f1,2 | sort
  done
}
# owners: owner, group, mode and kind of each entry of the data, in name order.
owners() { find "$(data)" -print0 2>/dev/null | xargs -0 stat -f '%N|%u|%g|%Mp%Lp|%HT' | LC_ALL=C sort -t'|' -k1,1; }
# acls: the ACL of each entry of the session data, without sizes and dates.
acls() {
  [ -d "$(data)/cell" ] || return 0
  find "$(data)/cell" -print0 | LC_ALL=C sort -z | xargs -0 -n1 /bin/sh -c 'echo "== $1"; ls -lde "$1" | sed 1d' sh
}
snapshot() { state > "$1.state"; owners > "$1.owners"; acls > "$1.acls"; }

# restored BEFORE NAME: the app is where it was, and its data is its old owner's. Reasons go to $WHY.
restored() {
  _b=$1 _a=$EV/$2; _p=$(pool_uid)
  until_ok 90 rows_run_as_svc || no "a server row does not run as _boldsvc 90 s after the undo"
  snapshot "$_a"
  cmp -s "$_b.state" "$_a.state" || no "receipt, fragments or rows differ from before ($_b.state, $_a.state)"
  # An entry in both lists has the same owner, group, mode and kind. Log and pid files may come and go.
  LC_ALL=C join -t'|' "$_b.owners" "$_a.owners" 2>/dev/null | awk -F'|' '$2!=$6 || $3!=$7 || $4!=$8 || $5!=$9' > "$_a.changed"
  [ ! -s "$_a.changed" ] || no "$(wc -l < "$_a.changed" | tr -d ' ') entries changed owner, mode or kind ($_a.changed)"
  _n=$(find "$(data)" -uid "$_p" 2>/dev/null | wc -l | tr -d ' ')
  [ "$_n" = 0 ] || no "$_n entries are still the pool user's"
  _n=$(find "$(data)" -uid 0 2>/dev/null | wc -l | tr -d ' ')
  [ "$_n" = 0 ] || no "$_n entries belong to root"
  # launchd starts macOS's own helpers for a user that ran a program (distnoted, cfprefsd, ...). They are not the app's.
  _l=$(ps -axo uid=,ppid=,command= | awk -v u="$_p" '$1==u && !($2==1 && $3 ~ "^(/usr/sbin|/usr/libexec|/System)/")' | tr -s ' \n' ' ;' | cut -c1-600)
  [ -z "$_l" ] || no "processes still run as uid $_p: $_l"
  ps -axo uid=,ppid=,command= | awk -v u="$_p" '$1==u' > "$_a.helpers"
}
rows_run_as_svc() {
  _s=$(svc_uid); _any=0
  for _pid in $(rows main | awk '$2!="timer"{print $3}'); do
    _any=1; [ "$_pid" != - ] && [ "$(uid_of "$_pid")" = "$_s" ] || return 1
  done
  [ $_any = 1 ]
}

# sample FILE: 5 times a second until FILE.stop exists: time, the journal's phase, and each process of the pool uid or
# from the app's component. The evidence for the soak's length, the uids and the short timer runs.
sample() {
  rm -f "$1.stop"
  perl -MTime::HiRes=time,sleep -e '
    my ($out, $jr, $uid, $comp) = @ARGV; $| = 1;
    open(my $o, ">", $out) or die; select((select($o), $| = 1)[0]);
    until (-e "$out.stop") {
      my $ph = "closed";
      if (open(my $j, "<", $jr)) { local $/; my $t = <$j>; close $j; $ph = $t =~ /"phase"\s*:\s*"(\w+)"/ ? $1 : "open"; }
      my $now = time;
      printf $o "%.2f %s - - - - - -\n", $now, $ph;
      for (`/bin/ps -axo pid=,ppid=,uid=,ruid=,svuid=,gid=,command=`) {
        s/^\s+//; my @f = split(/\s+/, $_, 7); chomp $f[6];
        next unless $f[2] == $uid || index($f[6], $comp) >= 0;
        printf $o "%.2f %s %s\n", $now, $ph, join(" ", @f);
      }
      sleep 0.2;
    }' "$1" "$(journal)" "$(pool_uid)" "$(comp_dir)/" &
  SAMPLER=$!
}
sample_end() { : > "$1.stop"; wait "$SAMPLER" 2>/dev/null; }

# crash_at POINT FILE: a killer that waits for the move to reach POINT, stops helperd, writes what the journal says
# at that moment to FILE, and kills helperd with SIGKILL. The point is read after the stop, so a late catch is seen.
crash_at() {
  rm -f "$2"
  perl -MTime::HiRes=time,sleep -e '
    my ($point, $jr, $pid, $out) = @ARGV; my $end = time + 300;
    sub class { my $t = ""; if (open(my $j, "<", $jr)) { local $/; $t = <$j>; close $j; }
      return "soak" if $t =~ /"phase"\s*:\s*"soak"/;
      return "registry" if $t =~ /"k"\s*:\s*"stop_rows"/;
      return "switch" if $t =~ /"k"\s*:\s*"retire_apps"/;
      return "data" if $t =~ /"k"\s*:\s*"data_back"/;
      return "stopped" if $t =~ /"k"\s*:\s*"restore"/;
      return $t eq "" ? "none" : "start"; }
    while (time < $end) {
      my $c = class();
      if ($c eq $point) {
        sleep 15 if $point eq "soak";
        kill "STOP", $pid; my $at = class(); kill "KILL", $pid;
        open(my $o, ">", $out); print $o "$at\n"; exit 0;
      }
      sleep 0.002;
    }' "$1" "$(journal)" "$(helperd_pid)" "$2" &
  KILLER=$!
}

# isolate FILE: run the verb. $RC is its exit code, FILE its answer.
isolate() {
  boldos app isolate "$APP" --json > "$1" 2> "$1.err"; RC=$?
  _j=$(jq -r '.job // empty' "$1" 2>/dev/null)
  if [ $RC = 5 ] && [ -n "$_j" ] && ! jq -e '.error // empty' "$1" >/dev/null 2>&1; then
    boldos job wait "$_j" --json > "$1" 2> "$1.err"; RC=$?
  fi
}
answer() { jq -r "$2 // empty" "$1" 2>/dev/null; }
server_pid() { rows "$1" | awk '$2!="timer" && $3!="-" {print $3; exit}'; }

begin() {
  [ $# = 1 ] || usage
  case " $APPS " in *" $1 "*) APP=$1 ;; *) usage ;; esac
  [ -f "$(receipt)" ] || die 69 "$APP is not installed: run prepare first"
  EV=$LAB/$APP-$(date +%Y%m%d-%H%M%S)-$CMD; mkdir -p "$EV"
  until_ok 180 helper_up || die 69 "helperd does not answer"
}
wants_main() { [ "$(jq -r '.runs_as // "svc"' "$(receipt)")" != pool ] || die 69 "$APP is already moved: this check needs a fresh VM"; }

# clean: the app is in the main tree with nothing open. Else an undo before this went wrong, and each later result
# would be about that: stop here.
clean() {
  wants_main
  ! move_open && until_ok 90 rows_run_as_svc && return
  die 1 "$APP is not clean (an open journal, or its rows do not run as _boldsvc): keep $LAB and start with a new VM"
}

# --- prepare ------------------------------------------------------------------------------------------------------
prepare() {
  _pkg="" _team=""
  while [ $# -gt 0 ]; do
    [ $# -ge 2 ] || usage
    case $1 in --lab-pkg) _pkg=$2 ;; --team) _team=$2 ;; *) usage ;; esac
    shift 2
  done
  _apps=ollama
  if [ -n "$_pkg$_team" ]; then
    [ -f "$_pkg" ] && [ -n "$_team" ] || usage
    _app=$(dirname "$_pkg")/app.json; [ -f "$_app" ] || die 69 "no app.json beside the lab package"
    _apps="ollama labpool"
  fi
  _cat=$(cd "$CUR/catalog" && pwd -P) || die 69 "no installed catalogue"
  # The catalogue under test is the release's own, edited as only root in this VM can: the mark, and for part B the lab app.
  [ -f "$LAB/catalog.json" ] || cp "$_cat/catalog.json" "$LAB/catalog.json"
  [ -f "$LAB/components.json" ] || cp "$_cat/components.json" "$LAB/components.json"
  jq '.apps |= map(if .id=="ollama" then .pool_tested=true else . end)' "$LAB/catalog.json" > "$LAB/c.new" &&
    cp "$LAB/components.json" "$LAB/p.new" || die 1 "the catalogue edit failed"
  if [ -n "$_pkg" ]; then
    jq --slurpfile lab "$_app" '.apps += $lab' "$LAB/c.new" > "$LAB/c.lab" && mv "$LAB/c.lab" "$LAB/c.new" &&
      jq --arg t "$_team" --arg s "$(shasum -a 256 "$_pkg" | cut -d' ' -f1)" --argjson n "$(stat -f %z "$_pkg")" \
        '.components.labpool={version:"1",url:"https://localhost:18443/labpool.http",sha256:$s,size:$n,team_id:$t,archive:"pkg",exe:"Payload/bin/labrow",license:"MIT"}' \
        "$LAB/components.json" > "$LAB/p.new" || die 1 "the catalogue edit failed"
  fi
  cat "$LAB/c.new" > "$_cat/catalog.json" && cat "$LAB/p.new" > "$_cat/components.json" || die 1 "the catalogue was not written"
  /Library/BoldOS/bin/bold-helperd --check-catalog "$_cat" || die 1 "helperd refuses the edited catalogue"
  _srv=""; [ -z "$_pkg" ] || lab_server "$_pkg"
  for APP in $_apps; do
    [ -f "$(receipt)" ] || boldos app install "$APP" --json > "$LAB/install-$APP.json" 2>&1 || { [ -z "$_srv" ] || kill "$_srv"; die 1 "$APP did not install: $LAB/install-$APP.json"; }
  done
  [ -z "$_srv" ] || kill "$_srv" 2>/dev/null
  for APP in $_apps; do
    # Entries that a re-own can get wrong: many (so a crash can hit the walk), deep, odd names, a private mode, a link.
    _d=$(data); _s="$_d/seed"
    sudo -u _boldsvc /bin/sh -c 'umask 027; mkdir -p "$1/many" "$1/a/b/c/d" && cd "$1" && i=0; while [ $i -lt 20000 ]; do : > "many/f$i"; i=$((i+1)); done
      echo x > "a/b/c/d/deep"; echo x > "with space"; echo x > "a/ümlaut"; echo x > private; chmod 0600 private; ln -sf private link' sh "$_s" || die 1 "the seed files were not made"
  done
  if [ -n "$_pkg" ]; then
    APP=labpool; _o=$(owner_uid)
    # The owner's own file with an entry of the owner's own in its ACL: the move must keep both.
    sudo -u "#$_o" /bin/sh -c 'echo x > "$1/mine" && chmod +a "everyone deny delete" "$1/mine"' sh "$(data)/cell" || die 1 "the owner cannot write the session data: is the owner logged in at the VM's screen?"
  fi
  APP=-; sleep 20
  boldos verify apps --json > "$LAB/verify-prepared.json"; _rc=$?
  [ $_rc = 0 ] || die 1 "verify is not green after prepare (exit $_rc): $LAB/verify-prepared.json"
  echo "prepared $_apps: macOS $(sw_vers -productVersion), BoldOS $(basename "$(cd "$CUR" && pwd -P)")"
}
# lab_server PKG: a throwaway https server for the one download (curl reads the CA file /etc/ssl/cert.pem). $_srv: its pid.
lab_server() {
  _w=$LAB/www; mkdir -p "$_w"
  if [ ! -f "$LAB/key.pem" ]; then
    printf '[req]\ndistinguished_name=d\nx509_extensions=v\nprompt=no\n[d]\nCN=localhost\n[v]\nsubjectAltName=DNS:localhost\nbasicConstraints=critical,CA:TRUE\n' > "$LAB/ssl.cnf"
    openssl req -x509 -newkey rsa:2048 -nodes -days 7 -config "$LAB/ssl.cnf" -keyout "$LAB/key.pem" -out "$LAB/cert.pem" 2>/dev/null || die 1 "no lab certificate"
    cat "$LAB/cert.pem" >> /etc/ssl/cert.pem
  fi
  { printf 'HTTP/1.0 200 OK\r\nContent-Length: %s\r\n\r\n' "$(stat -f %z "$1")"; cat "$1"; } > "$_w/labpool.http"
  (cd "$_w" && exec openssl s_server -accept 18443 -cert "$LAB/cert.pem" -key "$LAB/key.pem" -HTTP >/dev/null 2>&1) & _srv=$!
  sleep 1
}

# --- checks that end with the app not moved -----------------------------------------------------------------------
refused() { # ID EXIT TEXT-IN-ERROR: the verb refuses, nothing stops
  _was=$(rows main | awk '$2!="timer"' | sort); isolate "$EV/$1.json"
  [ $RC = "$2" ] || no "exit $RC, not $2: $(answer "$EV/$1.json" .error)"
  answer "$EV/$1.json" .error | grep -qi -- "$3" || no "the error does not say '$3': $(answer "$EV/$1.json" .error)"
  [ "$(rows main | awk '$2!="timer"' | sort)" = "$_was" ] || no "a server row stopped or restarted"
  no_journal || no "a journal is open"
}

# spoil FILE SECONDS: start a move, SECONDS into its soak run spoil_now, wait for the verb. $RC and FILE are the verb's.
spoil() {
  isolate_bg "$1"
  until_ok 240 in_soak || { wait "$VERB"; RC=$(cat "$1.rc"); no "the move never reached its soak: exit $RC, $(answer "$1" .error)"; return 1; }
  sleep "$2"; spoil_now
  wait "$VERB"; RC=$(cat "$1.rc")
}
isolate_bg() { rm -f "$1.rc"; ( isolate "$1"; echo "$RC" > "$1.rc" ) & VERB=$!; }
kill_row() { _k=$(server_pid apps); if [ -n "$_k" ]; then kill -9 "$_k"; else no "no server row runs in the apps tree"; fi; }

crash() { # POINT
  _ok=0
  for _try in 1 2 3; do
    snapshot "$EV/crash-$1.before"
    crash_at "$1" "$EV/crash-$1.at"; isolate "$EV/crash-$1.json"; wait "$KILLER"
    _at=$(cat "$EV/crash-$1.at" 2>/dev/null || echo "not caught")
    until_ok 60 helper_up || no "helperd did not come back in 60 s"
    until_ok 300 no_journal || { no "the move is still open 300 s after the crash"; break; }
    restored "$EV/crash-$1.before" "crash-$1.after"
    [ "$_at" != "$1" ] || { _ok=1; break; }
    [ -z "$WHY" ] || break
  done
  [ $_ok = 1 ] || [ -n "$WHY" ] || no "the crash never hit this point (last: $_at)"
  judge "crash-$1" "helperd killed at '$_at'; undone at its next start, rows as _boldsvc, data back"
}

before_quick() { # nothing may stop
  _cat=$(cd "$CUR/catalog" && pwd -P)
  cp "$_cat/catalog.json" "$EV/catalog.json"
  jq --arg a "$APP" '.apps |= map(if .id==$a then del(.pool_tested) else . end)' "$EV/catalog.json" > "$_cat/catalog.json"
  refused refuse-untested 4 "does not mark"; cat "$EV/catalog.json" > "$_cat/catalog.json"
  judge refuse-untested "exit 4, no row stopped"

  : > "$(data)/seed/foreign"; chown 0:0 "$(data)/seed/foreign"
  refused refuse-foreign 5 "belongs to uid 0"; rm -f "$(data)/seed/foreign"
  judge refuse-foreign "a root file in the data: exit 5, no row stopped"

  boldos app stop "$APP" --json > "$EV/stop.json" 2>&1
  isolate "$EV/refuse-stopped.json"
  [ $RC = 5 ] || no "exit $RC, not 5: $(answer "$EV/refuse-stopped.json" .error)"
  no_journal || no "a journal is open"
  boldos app start "$APP" --json > "$EV/start.json" 2>&1; until_ok 90 rows_run_as_svc || no "the app did not start again"
  judge refuse-stopped "a stopped app: exit 5"

  clean
  # The receipt names a user, and no account has its uid. Reversible: the account gets another uid, then its own again.
  _p=$(pool_uid); _u=$(pool_name); snapshot "$EV/user-gone.before"
  dscl . -change "/Users/$_u" UniqueID "$_p" 989 || no "dscl did not change the account"
  dscacheutil -flushcache; sleep 2
  if [ -n "$WHY" ]; then :
  else
    _was=$(rows main | awk '$2!="timer"' | sort)
    isolate_bg "$EV/user-gone.json"; _opened=0
    while kill -0 "$VERB" 2>/dev/null; do
      if move_open && [ $_opened = 0 ]; then _opened=1; fi
      # It went on: end it in its soak, so the app is not moved to a user that does not exist.
      if in_soak; then kill_row; sleep 5; fi
      sleep 1
    done
    wait "$VERB"; RC=$(cat "$EV/user-gone.json.rc")
    [ $_opened = 0 ] || no "the move started, though no account has uid $_p"
    [ $RC != 0 ] || no "the move passed with no such account"
    [ $_opened = 1 ] || [ "$(rows main | awk '$2!="timer"' | sort)" = "$_was" ] || no "a server row stopped or restarted"
  fi
  dscl . -change "/Users/$_u" UniqueID 989 "$_p"; dscacheutil -flushcache; sleep 2
  until_ok 330 no_journal || no "a journal stayed open"
  _w=$WHY; WHY=""; restored "$EV/user-gone.before" user-gone.after; WHY="$_w${_w:+${WHY:+; }}$WHY"
  judge user-gone "refused before anything stopped (exit $RC)"
}

before_crash() { for _pt in stopped data registry; do clean; crash $_pt; done; }

before_soak() {
  # A receipt with no user: the move takes one before anything stops, and a failure keeps it.
  _u=$(pool_name); snapshot "$EV/user-none.before"
  jq -c 'del(.user)' "$(receipt)" > "$EV/r.json" && cat "$EV/r.json" > "$(receipt)"
  spoil_now() { kill_row; }
  spoil "$EV/user-none.json" 5
  [ "$(answer "$EV/user-none.json" .data.outcome)" = restored ] || no "exit $RC, outcome $(answer "$EV/user-none.json" .data.outcome)"
  _got=$(pool_name)
  if [ -z "$_got" ]; then no "the receipt has no user after the failed move"
  else
    dscl . -read "/Users/$_got" UniqueID 2>/dev/null | grep -q " $(pool_uid)\$" || no "$_got is no account with uid $(pool_uid)"
    restored "$EV/user-none.before" user-none.after
  fi
  judge user-none "a user was taken ($_got, before: $_u), kept after the failure, and no data is root's"

  clean; crash soak

  clean
  # Late in the soak a row restarts: the watch still sees it, and the move is undone.
  snapshot "$EV/late.before"; spoil_now() { kill_row; }
  spoil "$EV/late.json" 100
  [ $RC = 2 ] || no "exit $RC, not 2"
  [ "$(answer "$EV/late.json" .data.failed)" = soak ] || no "failed: $(answer "$EV/late.json" .data.failed), not soak"
  [ "$(answer "$EV/late.json" .data.outcome)" = restored ] || no "outcome $(answer "$EV/late.json" .data.outcome)"
  no_journal || no "a journal is open"
  judge late-failure "a row killed 100 s into the soak: exit 2, undone"
  restored "$EV/late.before" late.after
  judge owner-back "after the undo each entry has its old owner, group, mode and kind; none is root's or the pool user's"
  if [ "$APP" = labpool ]; then
    grep -q "everyone deny delete" "$EV/late.after.acls" || no "the owner's own ACL entry is gone"
    grep -q "$(pool_name)" "$EV/late.after.acls" && no "an ACL entry still names $(pool_name)"
    grep -vE 'who-|from-hub|link\.json' "$EV/late.before.acls" > "$EV/a1"; grep -vE 'who-|from-hub|link\.json' "$EV/late.after.acls" > "$EV/a2"
    cmp -s "$EV/a1" "$EV/a2" || no "the ACLs differ ($EV/a1, $EV/a2)"
    judge acl-back "each ACL is as before, the owner's own entry too"
  fi
}

before_undo() {
  # An undo that cannot finish: a locked file that is the pool user's cannot change owner.
  snapshot "$EV/undo.before"; _l=$(data)/seed/private
  spoil_now() { chflags uchg "$_l"; kill_row; }
  spoil "$EV/undo.json" 5
  [ "$(answer "$EV/undo.json" .data.outcome)" = partial ] || no "outcome $(answer "$EV/undo.json" .data.outcome), not partial"
  move_open || no "no journal is open"
  for _v in "app start" "app upgrade" "app remove" "app isolate"; do
    # shellcheck disable=SC2086
    boldos $_v "$APP" --json > "$EV/undo-verb.json" 2>&1; _c=$?
    [ $_c = 5 ] || no "'$_v' exits $_c, not 5"
  done
  boldos verify apps --json > "$EV/undo-verify.json" 2>&1 && no "verify is green"
  grep -q "$APP.upgrade_open" "$EV/undo-verify.json" || no "verify has no line $APP.upgrade_open"
  [ -z "$(rows main)" ] || no "the old rows are registered again over data that is not back"
  judge undo-blocked "a locked file: outcome partial, four verbs exit 5, verify red, the old rows stay out"
  sleep 45; move_open || no "the journal went while the file was still locked"
  _h=$(helperd_pid); kill -9 "$_h"; until_ok 60 helper_up || no "helperd did not come back"
  sleep 20; move_open || no "the journal went at a restart while the file was still locked"
  chflags nouchg "$_l"; _t0=$(date +%s)
  until_ok 330 no_journal || no "the undo was not finished 330 s after the file was unlocked"
  _t1=$(( $(date +%s) - _t0 ))
  [ -n "$WHY" ] || restored "$EV/undo.before" undo.after
  judge undo-retries "still open after a retry and a helperd restart; finished by itself $_t1 s after the unlock"
}

before() {
  case ${2:-all} in all) _groups="quick crash soak undo" ;; quick|crash|soak|undo) _groups=$2 ;; *) usage ;; esac
  begin "$1"
  for _g in $_groups; do clean; "before_$_g"; done
}

# --- a reset in the soak ------------------------------------------------------------------------------------------
hard_reset() {
  begin "$@"; clean
  snapshot "$LAB/reset-$APP.before"; sync; isolate_bg "$EV/reset.json"
  until_ok 240 in_soak || die 1 "the move never reached its soak"
  sleep 15; echo "resetting the VM now, with no sync"; reboot -nq
}
after_reset() {
  begin "$@"
  [ -f "$LAB/reset-$APP.before.state" ] || die 69 "run hard-reset $APP first"
  until_ok 420 no_journal || no "the move is still open 420 s after the boot"
  restored "$LAB/reset-$APP.before" reset.after
  judge reset-undone "the VM was reset in the soak: undone after the boot"
}

# --- the move that must pass --------------------------------------------------------------------------------------
# check_running: each server row's process and its uid, as the kernel says. Reasons go to $WHY.
check_running() {
  _p=$(pool_uid)
  rows apps > "$EV/rows"; [ -s "$EV/rows" ] || no "the apps tree has no row of $APP"
  [ -z "$(rows main)" ] || no "the main tree still has a row of $APP"
  while read -r _r _k _pid; do
    [ "$_k" = timer ] && continue
    [ "$_pid" != - ] && [ "$(uid_of "$_pid")" = "$_p" ] || no "$_r: pid $_pid, uid $(uid_of "$_pid"), not $_p"
  done < "$EV/rows"
}
move() {
  begin "$@"; clean
  owners > "$EV/before.owners"; _t0=$(date +%s)
  sample "$EV/samples"; isolate "$EV/move.json"; sleep 65; sample_end "$EV/samples"
  _p=$(pool_uid); _n=$(pool_name)
  [ $RC = 0 ] || no "exit $RC: $(answer "$EV/move.json" .error)"
  [ "$(answer "$EV/move.json" .data.state)" = isolated ] || no "state $(answer "$EV/move.json" .data.state)"
  [ "$(jq -r .runs_as "$(receipt)")" = pool ] || no "the receipt does not say runs_as pool"
  no_journal || no "a journal is open"
  judge move-ok "exit 0, isolated as $_n ($_p)"
  [ $RC = 0 ] || { echo "$me: the move failed: the checks of a moved app are not run" >&2; return; }

  _s=$(awk '$2=="soak"{if(!a)a=$1; b=$1} END{printf "%d", b-a}' "$EV/samples")
  [ "$_s" -ge $((SOAK - 1)) ] || no "the soak was $_s s"
  judge soak-120 "the journal said 'soak' for $_s s"

  check_running; judge uid-rows "each server row runs as $_p, none is left in the main tree"

  # From the soak on, nothing from the component runs as another uid. The session row is the owner's.
  _o=$(owner_uid)
  awk -v p="$_p" -v o="$_o" -v c="$(comp_dir)/" '$3!="-" && ($2=="soak"||$2=="committed"||$2=="closed"&&soaked) && index($9,c)==1 {
      if (($5!=p||$6!=p||$7!=p) && !($5==o && $0 ~ / session /)) print } $2=="soak"{soaked=1}' "$EV/samples" > "$EV/wrong-uid"
  [ ! -s "$EV/wrong-uid" ] || no "$(wc -l < "$EV/wrong-uid" | tr -d ' ') samples of another uid ($EV/wrong-uid)"
  awk -v p="$_p" '$2=="soak" && $5==p{f=1} END{exit !f}' "$EV/samples" || no "no process of uid $_p was sampled in the soak"
  judge uid-children "in every sample from the soak on, each process of the app has real, effective and saved uid $_p"

  if [ "$APP" = labpool ]; then
    for _r in labpool-tick labpool-beat; do
      _c=$(jq -s --argjson t "$_t0" --argjson p "$_p" --arg r "$_r" '[.[]|select(.ts>=$t and .row==$r and .uid==$p and .euid==$p)]|length' "$(data)/state/who-$_r.jsonl" 2>/dev/null || echo 0)
      [ "${_c:-0}" -ge 2 ] || no "$_r wrote ${_c:-0} runs as $_p, not 2 or more"
    done
    _swap=$(awk '$2=="soak"{print int($1); exit}' "$EV/samples")
    _c=$(cat "$(data)"/state/who-labpool-tick.jsonl "$(data)"/state/who-labpool-beat.jsonl | jq -s --argjson t "$_swap" --argjson p "$_p" '[.[]|select(.ts>=$t and .uid!=$p)]|length')
    [ "$_c" = 0 ] || no "$_c timer runs after the switch had another uid"
    judge uid-timers "both timers wrote at least 2 runs as $_p, none as another uid after the switch"
    cat "$(data)"/state/who-*.jsonl | jq -s --argjson p "$_p" '[.[]|select(.uid==$p)|{row,gid,egid,groups,root_again}]|unique' > "$EV/groups.json"
    jq -e --argjson g $NOGROUP 'length>=3 and all(.[]; .gid==$g and .egid==$g and .groups==[$g] and .root_again==false)' "$EV/groups.json" >/dev/null || no "see $EV/groups.json"
  else
    # Ollama does not say its groups: the same drop, with perl. Call 79 is getgroups(2), the kernel's own list. Perl's $( is
    # not: libc asks opendirectoryd, which adds the groups that every user of the Mac is in.
    (cd / && "$SUP" drop-exec "$_p" $NOGROUP -- /usr/bin/perl -e '$b = pack "L16"; $n = syscall 79, 16, $b;
      print "$< $> ", join(" ", (unpack "L16", $b)[0 .. $n - 1]), "\n"; $< = 0; $> = 0; print "$< $>\n"') 2>&1 |
      sed "s/-2/$NOGROUP/g" > "$EV/groups.txt"
    [ "$(sed -n 1p "$EV/groups.txt" | tr ' ' '\n' | uniq | tr '\n' ' ')" = "$_p $NOGROUP " ] || no "$(sed -n 1p "$EV/groups.txt")"
    [ "$(sed -n 2p "$EV/groups.txt")" = "$_p $_p" ] || no "after setuid(0): $(sed -n 2p "$EV/groups.txt")"
  fi
  judge groups "the kernel's group list is only $NOGROUP, and setuid(0) fails"
  for _g in admin wheel staff _boldctl; do dsmemberutil checkmembership -u "$_p" -g "$(dscl . -read "/Groups/$_g" PrimaryGroupID | awk '{print $2}')" | grep -q "is not a member" || no "$_n is in $_g"; done
  judge directory "opendirectoryd says $_n is in none of admin, wheel, staff, _boldctl"

  owners > "$EV/after.owners"
  _want=700; [ "$APP" = labpool ] && _want=710
  [ "$(stat -f '%u %Lp' "$(data)")" = "$_p $_want" ] || no "the data dir is $(stat -f '%u %Lp' "$(data)"), not $_p $_want"
  _c=$(find "$(data)" -uid "$(svc_uid)" ! -type l ! -type s ! -type p 2>/dev/null | wc -l | tr -d ' ')
  [ "$_c" = 0 ] || no "$_c files or dirs are still _boldsvc's"
  _c=$(find "$(data)" -uid 0 2>/dev/null | wc -l | tr -d ' '); [ "$_c" = 0 ] || no "$_c entries are root's"
  LC_ALL=C join -t'|' "$EV/before.owners" "$EV/after.owners" 2>/dev/null | awk -F'|' '$3!=$7||$4!=$8' | grep -v "^$(data)|" > "$EV/mode-changed"
  [ ! -s "$EV/mode-changed" ] || no "$(wc -l < "$EV/mode-changed" | tr -d ' ') entries changed group or mode ($EV/mode-changed)"
  sudo -u _boldsvc ls "$(data)" >/dev/null 2>&1 && no "_boldsvc can still list the data"
  judge data-owner "the data dir is $_p $_want, its files are $_p's with their old modes, and _boldsvc cannot list it"

  if [ "$APP" = labpool ]; then
    _c=$(data)/cell
    [ "$(stat -f %u "$_c")" = "$_o" ] && [ "$(stat -f %u "$_c/mine")" = "$_o" ] || no "the session dir or the owner's file is not the owner's"
    acls > "$EV/after.acls"
    grep -q "$_n" "$EV/after.acls" || no "no ACL entry names $_n"
    grep -q "_boldsvc" "$EV/after.acls" && no "an ACL entry still names _boldsvc"
    grep -q "everyone deny delete" "$EV/after.acls" || no "the owner's own ACL entry is gone"
    tail -1 "$_c/who-labpool-cell.jsonl" | jq -e --argjson o "$_o" --argjson t "$_t0" '.uid==$o and .ts>=$t' >/dev/null || no "the session row did not start again as the owner"
    judge session-owner "the session data and its row stay the owner's; the ACLs name $_n; the owner's own entry stays"
    tail -100 "$(data)/state/hub-to-cell.jsonl" | jq -s -e --argjson p "$_p" 'length==100 and all(.[]; .uid==$p and .read==0 and .write==0)' >/dev/null || no "see $(data)/state/hub-to-cell.jsonl"
    judge hub-to-cell "100 s of reads and writes of the session data by the server row as $_p, no error"
  fi

  for _r in $(cut -d' ' -f1 "$EV/rows"); do
    _d=$APPS_STATE/logs/$_r
    [ "$(stat -f '%u %Lp' "$_d" 2>/dev/null)" = "0 700" ] || no "$_d is $(stat -f '%u %Lp' "$_d" 2>&1)"
    sudo -u "#$_o" ls "$_d" >/dev/null 2>&1 && no "the owner can list $_d"
    # shellcheck disable=SC2024
    sudo -u "#$_o" /usr/local/bin/boldos logs "$_r" --json > "$EV/logs-$_r.json" 2>&1 || no "boldos logs $_r fails for the owner"
  done
  judge logs-root "each row's log dir is root's 0700, and 'boldos logs' reads it"
  _f=$(find "$AS" -name pool-uids.json 2>/dev/null | head -1)
  [ -n "$_f" ] && jq -e --argjson p "$_p" '.uids|index($p)!=null' "$_f" >/dev/null || no "pool-uids.json does not hold $_p ($_f)"
  judge lifeboat "pool-uids.json holds $_p"
  boldos verify apps --json > "$EV/verify.json"; _c=$?
  [ $_c = 0 ] || no "exit $_c ($EV/verify.json)"
  judge verify-green "boldos verify apps exits 0"
  _was=$(rows apps | awk '$2!="timer"' | sort); isolate "$EV/again.json"
  [ $RC = 0 ] && [ "$(answer "$EV/again.json" .data.state)" = already_isolated ] || no "exit $RC, $(answer "$EV/again.json" .data.state)"
  [ "$(rows apps | awk '$2!="timer"' | sort)" = "$_was" ] || no "a row restarted"
  judge again "a second move changes nothing"
}

boot_check() {
  [ $# = 2 ] || usage
  case $2 in login|nologin) ;; *) usage ;; esac
  begin "$1"
  _c=$(stat -f %Su /dev/console)
  case $2:$_c in
    nologin:root) ;; nologin:*) no "$_c is logged in: turn automatic login off and reboot" ;;
    login:root) no "nobody is logged in at the VM's screen" ;;
  esac
  # The load gate holds an app back for up to 10 minutes after a boot, while the Mac is busy.
  until_ok 660 all_apps_rows || no "a server row has no process as the pool user 660 s after this check began"
  check_running
  if [ "$APP" = labpool ]; then
    _b=$(sysctl -n kern.boottime | sed 's/^{ sec = \([0-9]*\).*/\1/'); sleep 70
    for _r in labpool-tick labpool-beat; do
      jq -s -e --argjson b "$_b" --argjson p "$(pool_uid)" --arg r "$_r" '[.[]|select(.ts>$b and .row==$r)] | length>=1 and all(.[]; .uid==$p)' "$(data)/state/who-$_r.jsonl" >/dev/null || no "$_r did not run as the pool user since the boot"
    done
    if [ "$2" = login ]; then
      jq -s -e --argjson b "$_b" --argjson o "$(owner_uid)" 'last | .ts>$b and .uid==$o' "$(data)/cell/who-labpool-cell.jsonl" >/dev/null || no "the session row did not start after the login"
    fi
  fi
  green() { boldos verify apps --json > "$EV/verify.json"; }
  until_ok 120 green || no "verify is not green ($EV/verify.json)"
  judge "boot-$2" "after a reboot ($2) each row runs as $(pool_uid)"
}
all_apps_rows() {
  _u=$(pool_uid); _any=0
  for _q in $(rows apps | awk '$2!="timer"{print $3}'); do _any=1; [ "$_q" != - ] && [ "$(uid_of "$_q")" = "$_u" ] || return 1; done
  [ $_any = 1 ]
}

remove_app() {
  begin "$@"; _p=$(pool_uid); _d=$(data)
  boldos app remove "$APP" --json > "$EV/remove.json" 2>&1; _c=$?
  [ $_c = 0 ] || no "exit $_c ($EV/remove.json)"
  [ "$(answer "$EV/remove.json" .data.user.state)" = free ] || no "the user was not freed: $(answer "$EV/remove.json" '.data.notes[]')"
  [ -d "$_d" ] || no "the data is gone, though there was no --purge"
  _n=$(find "$_d" -uid "$_p" 2>/dev/null | wc -l | tr -d ' '); [ "$_n" = 0 ] || no "$_n entries are still uid $_p's"
  _n=$(find "$_d" -uid 0 2>/dev/null | wc -l | tr -d ' '); [ "$_n" = 0 ] || no "$_n entries are root's"
  [ "$(stat -f '%u %Lp' "$_d")" = "$(svc_uid) 750" ] || no "the data dir is $(stat -f '%u %Lp' "$_d")"
  [ "$(ps -axo uid= | awk -v u="$_p" '$1==u' | wc -l | tr -d ' ')" = 0 ] || no "a process of uid $_p still runs"
  judge remove-back "removed; the kept data is _boldsvc's 0750 again, none is root's or uid $_p's, and the user is free"
}

report() {
  [ -f "$RES" ] || die 69 "no results yet"
  _fails=0 _done=""
  for APP in $APPS; do
    _w=$WANT _left=0; [ "$APP" = labpool ] && _w="$WANT $WANT_LAB"
    for _i in $_w; do
      _l=$(awk -F'\t' -v a="$APP" -v i="$_i" '$2==a && $3==i {r=$4 "\t" $5} END{print r}' "$RES")
      printf '%-8s %-8s %-15s %s\n' "$(printf '%s' "${_l:-NOT-RUN}" | cut -f1)" "$APP" "$_i" "$(printf '%s' "$_l" | cut -sf2)"
      case $_l in PASS*) ;; FAIL*) _fails=$((_fails + 1)); _left=$((_left + 1)) ;; *) _left=$((_left + 1)) ;; esac
    done
    [ $_left != 0 ] || _done="$_done$APP "
  done
  [ $_fails = 0 ] || { echo "NOT PASSED: $_fails criteria failed"; exit 1; }
  case $_done in
    "ollama labpool ") echo "ROUND PASSED" ;;
    "ollama ") echo "PART A PASSED (ollama). Not run: part B, every labpool line above; only it has timers, session data and ACLs ($WANT_LAB)" ;;
    "labpool ") echo "PART B PASSED (labpool). Not run or not complete here: part A, the ollama lines above" ;;
    *) echo "NOT PASSED: checks are missing, see NOT-RUN above"; exit 1 ;;
  esac
}

# --- dispatch: the words first, then root, then a VM -------------------------------------------------------------
CMD=${1:-}; [ $# -gt 0 ] && shift
case $CMD in
  lab-pkg) lab_pkg "$@"; exit 0 ;;
  prepare) [ $# = 0 ] || [ $# = 4 ] || usage ;;
  before) [ $# = 1 ] || [ $# = 2 ] || usage ;;
  hard-reset|after-reset|move|remove) [ $# = 1 ] || usage ;;
  boot-check) [ $# = 2 ] || usage ;;
  report) [ $# = 0 ] || usage ;;
  *) usage ;;
esac
[ "$(id -u)" = 0 ] || die 77 "run it with sudo"
[ "$(sysctl -n kern.hv_vmm_present 2>/dev/null)" = 1 ] || die 77 "this is not a VM: the move is tested in VMs only"
for _t in jq perl openssl; do [ -x "/usr/bin/$_t" ] || die 69 "no /usr/bin/$_t"; done
PATH=/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin; export PATH
umask 077; mkdir -p "$LAB"
case $CMD in
  prepare) prepare "$@" ;;
  before) before "$@" ;;
  hard-reset) hard_reset "$@" ;;
  after-reset) after_reset "$@" ;;
  move) move "$@" ;;
  boot-check) boot_check "$@" ;;
  remove) remove_app "$@" ;;
  report) report ;;
esac
exit $BAD
