#!/bin/sh
# tests/stress/kill-order.sh: who does the lifeboat's last resort take first, when a role uid holds a lot of memory and
# does nothing (Ollama with a loaded model), and a process of the owner grows until swap runs out (a runaway agent)?
# docs/parts/lifeboat.md, "Role uids first" and "The grower".
#
# FOR A THROWAWAY macOS VM (or a dedicated test Mac) ONLY: it runs swap out on purpose, and a lifeboat that does not act
# in time means a kernel panic. BoldOS installed, `last_resort` armed (what ships), passwordless sudo, no other load.
#   BOLD_STRESS_DEDICATED=yes sh tests/stress/kill-order.sh                a release with decide::GROWER_FIRST false:
#       PASS = the first victim is the idle role process, and the kill line names the grower ("log only: pid N").
#   BOLD_STRESS_DEDICATED=yes ORDER=first sh tests/stress/kill-order.sh    a build with GROWER_FIRST true:
#       PASS = the first victim is the grower, and the idle role process still runs 10 s later.
# Run it 3 times: one run proves little. Exit 0 PASS, 1 FAIL, 2 it could not start or no last-resort kill came
# (inconclusive: a larger RATE_MB or a smaller FREE_MB). The kill lines are in STRESS_OUT.
# STRESS_SECS (900) the hard stop; HOLD_MB (20 % of RAM, at least 1536) the idle process; RATE_MB (100) the growth per
# second (the line of "fast" is 26); FREE_MB (6144) the disk space left, so that swap can run out. A run that ended in a
# panic leaves its fill file: delete /var/tmp/boldos-stress, or the VM.
STRESS_SECS=${STRESS_SECS:-900}
. "$(dirname "$0")/lib.sh"
stress_preflight
sudo -n true 2>/dev/null || die "needs passwordless sudo"
ORDER=${ORDER:-log}
case $ORDER in log|first) ;; *) die "ORDER is log or first" ;; esac
LB="/Library/Application Support/BoldOS/lifeboat"
[ "$(sudo -n plutil -extract last_resort raw -o - "$LB/status.json" 2>/dev/null)" = armed ] || die "the lifeboat does not run, or last_resort is not armed"
role=$(id -u _boldsvc 2>/dev/null) || die "no _boldsvc user"
sudo -n grep -q "\"role_uids\":\[$role\]" "$LB/roles.json" || die "roles.json does not name _boldsvc ($role)"
ram_mb=$(( $(sysctl -n hw.memsize) / 1048576 ))
hold=${HOLD_MB:-$((ram_mb / 5 > 1536 ? ram_mb / 5 : 1536))}; rate=${RATE_MB:-100}; left=${FREE_MB:-6144}
case $hold$rate$left in *[!0-9]*) die "HOLD_MB, RATE_MB and FREE_MB must be numbers" ;; esac

pid_in() { cat "$STRESS_DIR/$1.pid" 2>/dev/null; }
runs() { [ -n "$(pid_in "$1")" ] && ps -p "$(pid_in "$1")" >/dev/null; }
finish() { for n in role owner; do runs $n && sudo -n kill -KILL "$(pid_in $n)" 2>/dev/null; done; stress_cleanup; }
trap finish EXIT

# hog <name> <MB at once> <MB more per second>: incompressible memory. It writes its pid, and ends by itself (alarm).
cat > "$STRESS_DIR/hog.pl" <<'PERL'
my ($dir, $name, $mb, $rate, $life) = @ARGV;
alarm $life;
open(my $p, ">", "$dir/$name.pid") or die; print $p $$; close $p;
open(my $r, "<", "/dev/urandom") or die;
my @a;
sub grow { for (1 .. $_[0]) { push @a, ""; read($r, $a[-1], 1 << 20) == 1 << 20 or die } }
grow($mb);
open(my $d, ">", "$dir/$name.full") or die; close $d;
while (1) { select(undef, undef, undef, 0.25); grow(int($rate / 4)) }
PERL
full() { i=0; while [ ! -e "$STRESS_DIR/$1.full" ]; do [ $i -lt 120 ] || die "the $1 process did not start"; sleep 1; i=$((i + 1)); done; }

free=$(df -m "$STRESS_DIR" | awk 'NR==2 {print $4}')
[ "$free" -le "$left" ] || dd if=/dev/zero of="$STRESS_DIR/fill" bs=1m count=$((free - left)) 2>/dev/null
t0=$(( $(date +%s) * 1000 ))
sudo -n -u _boldsvc /usr/bin/perl "$STRESS_DIR/hog.pl" "$STRESS_DIR" role "$hold" 0 "$STRESS_SECS" & stress_bg $!
full role
sleep 30   # it is idle now
/usr/bin/perl "$STRESS_DIR/hog.pl" "$STRESS_DIR" owner 256 "$rate" "$STRESS_SECS" & stress_bg $!
full owner
emit "{\"stress\":\"kill-order\",\"order\":\"$ORDER\",\"role_pid\":$(pid_in role),\"role_mb\":$hold,\"owner_pid\":$(pid_in owner),\"owner_mb_s\":$rate,\"ram_mb\":$ram_mb,\"ts\":$(date +%s)}"

kills() { sudo -n cat "$LB/lifeboat.jsonl" | awk -v s="$t0" -F'"ts":' '/"ev":"kill"/ && /"tier":"last-resort/ { split($2, x, ","); if (x[1] >= s) print }'; }
while stress_left && runs owner && [ -z "$(kills | head -1)" ]; do sleep 1; done
sleep 10
role_runs=$(runs role && echo true || echo false)
kills | while read -r l; do emit "$l"; done
first=$(kills | head -1)
[ -n "$first" ] || { echo "kill-order: INCONCLUSIVE: no last-resort kill" >&2; exit 2; }
victim=$(printf '%s' "$first" | plutil -extract pid raw -o - -)
verdict=FAIL
if [ "$ORDER" = log ]; then
  case $first in *"log only: pid $(pid_in owner) ("*) [ "$victim" != "$(pid_in role)" ] || verdict=PASS ;; esac
elif [ "$victim" = "$(pid_in owner)" ] && [ "$role_runs" = true ]; then
  verdict=PASS
fi
emit "{\"stress\":\"kill-order\",\"verdict\":\"$verdict\",\"order\":\"$ORDER\",\"first_victim\":$victim,\"role_runs\":$role_runs,\"ts\":$(date +%s)}"
[ "$verdict" = PASS ]
