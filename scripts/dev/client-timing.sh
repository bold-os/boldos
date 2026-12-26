#!/bin/sh
# scripts/dev/client-timing.sh: where does the boldos client's time go? (docs/history/contract-v1-full.md, "BOLD_TIMING")
#
#   scripts/dev/client-timing.sh [-n N] [-e EVENTS_DIR] [--] <boldos args...>
#   scripts/dev/client-timing.sh -n 50 status --json
#
# Runs `boldos <args>` N times (default 20) with BOLD_TIMING=1. For each run a perl wrapper takes a clock
# (Time::HiRes) in the child right before exec and another after the child is reaped, then joins them with the
# client's own timing line (stderr) and, when it can read them, the helperd `verb.call` event of that call.
# It prints p50, p90 and max for each phase, in milliseconds.
#
# Phases: exec_to_main (exec, dyld, runtime start: main entry minus the clock before exec), main_to_connect
# (arguments, socket choice, the connect call), write_request, wait_first_byte (helperd accept, queue, verb, reply),
# read_rest, parse_print_exit (JSON parse, print, flush), teardown (exit to reaped), total. helperd rows, from the event
# (`accept_ms`, `dur_ms`), appear when the event files are readable and the call was not coalesced.
#
# Both clocks are the same system clock: run it on one box. BOLDOS=<path> names the binary (default: boldos).
# EVENTS_DIR is helperd's event directory (default: /Library/Application Support/BoldOS/events/helperd). Note:
# helperd writes a Tier 0 verb.call event at most once per 10 s per verb (docs/parts/guard.md), so a `status` run
# joins few events. A call that fails (for example `boldos app no-such-app`) writes one every time.
# POSIX sh and perl (core modules only). Needs no root; reading the event files needs the _boldctl group.
set -eu

N=20
EVENTS="/Library/Application Support/BoldOS/events/helperd"
while [ $# -gt 0 ]; do
  case $1 in
    -n) N=${2:?-n needs a number}; shift 2;;
    -e) EVENTS=${2:?-e needs a directory}; shift 2;;
    --) shift; break;;
    -h|--help) sed -n '2,22p' "$0"; exit 0;;
    *) break;;
  esac
done
case $N in *[!0-9]*|'') echo "client-timing: -n must be a number" >&2; exit 2;; esac
[ $# -gt 0 ] || { echo "client-timing: give the boldos arguments, for example: status --json" >&2; exit 2; }
BIN=${BOLDOS:-boldos}
command -v perl >/dev/null || { echo "client-timing: perl not found" >&2; exit 2; }

TMP=$(mktemp -d "${TMPDIR:-/tmp}/client-timing.XXXXXX")
trap 'rm -rf "$TMP"' EXIT INT TERM

i=1
while [ "$i" -le "$N" ]; do
  BOLD_TIMING=1 perl -MTime::HiRes=time -e '
    my ($t0f, $t1f, $err, @cmd) = @ARGV;
    my $pid = fork();
    die "fork: $!" unless defined $pid;
    if (!$pid) {
      open(STDOUT, ">", "/dev/null"); open(STDERR, ">", $err);
      open(my $f, ">", $t0f) or die; printf $f "%.0f\n", time() * 1e6; close $f;
      exec { $cmd[0] } @cmd; exit 127;
    }
    waitpid($pid, 0);
    open(my $g, ">", $t1f) or die; printf $g "%.0f\n", time() * 1e6; close $g;
  ' "$TMP/t0.$i" "$TMP/t1.$i" "$TMP/err.$i" "$BIN" "$@"
  i=$((i + 1))
done

perl -MJSON::PP -e '
  my ($tmp, $n, $events) = @ARGV;
  my @evs;
  if (-d $events) {
    opendir(my $d, $events);
    for my $f (grep { /\.jsonl$/ } readdir $d) {
      open(my $h, "<", "$events/$f") or next;
      while (<$h>) { next unless /"verb\.call"/; my $e = eval { decode_json($_) } or next; push @evs, $e; }
    }
  }
  sub ms { my $t = shift; $t =~ /^(\d+)-(\d+)-(\d+)T(\d+):(\d+):(\d+)\.(\d+)Z$/ or return;
    my ($y,$m,$d,$H,$M,$S,$f) = ($1,$2,$3,$4,$5,$6,$7); $y-- if $m <= 2;
    my $era = int($y / 400); my $yoe = $y - $era * 400; my $mp = ($m + 9) % 12;
    my $doy = int((153 * $mp + 2) / 5) + $d - 1; my $doe = $yoe * 365 + int($yoe/4) - int($yoe/100) + $doy;
    return ((($era * 146097 + $doe - 719468) * 24 + $H) * 60 + $M) * 60000 + $S * 1000 + $f; }
  my %col; my $used = 0; my $matched = 0;
  my @names = qw(exec_to_main main_to_connect write_request wait_first_byte read_rest parse_print_exit teardown total helperd_accept helperd_verb);
  for my $i (1 .. $n) {
    my ($t0, $t1); for ([\$t0, "t0"], [\$t1, "t1"]) { open(my $f, "<", "$tmp/$_->[1].$i") or next; chomp(${$_->[0]} = <$f>); }
    open(my $f, "<", "$tmp/err.$i") or next; my $line; while (<$f>) { $line = $_ if /"bold_timing"/ } next unless $line && $t0 && $t1;
    my $j = eval { decode_json($line) } or next;
    $used++;
    my $m = sub { $j->{$_[0]} };
    my %v = (exec_to_main => $m->("main_entry_wall_us") - $t0, total => $m->("exit_wall_us") - $t0, teardown => $t1 - $m->("exit_wall_us"));
    $v{main_to_connect} = $m->("connect_mono_us") if defined $m->("connect_mono_us");
    $v{write_request} = $m->("request_written_mono_us") - $m->("connect_mono_us") if defined $m->("request_written_mono_us") && defined $m->("connect_mono_us");
    $v{wait_first_byte} = $m->("first_byte_mono_us") - $m->("request_written_mono_us") if defined $m->("first_byte_mono_us") && defined $m->("request_written_mono_us");
    $v{read_rest} = $m->("response_complete_mono_us") - $m->("first_byte_mono_us") if defined $m->("response_complete_mono_us") && defined $m->("first_byte_mono_us");
    $v{parse_print_exit} = $m->("exit_mono_us") - $m->("response_complete_mono_us") if defined $m->("response_complete_mono_us");
    if (defined $m->("connect_wall_us")) {
      my ($lo, $hi) = (int($m->("connect_wall_us") / 1000) - 1, int($m->("exit_wall_us") / 1000) + 1);
      for my $e (@evs) { my $t = ms($e->{ts}) // next; next if $t < $lo || $t > $hi;
        my $d = $e->{data} || {}; next unless defined $d->{accept_ms};
        $v{helperd_accept} = $d->{accept_ms} * 1000; $v{helperd_verb} = ($e->{dur_ms} // 0) * 1000; $matched++; last; }
    }
    push @{ $col{$_} }, $v{$_} for grep { defined $v{$_} } keys %v;
  }
  die "client-timing: no run printed a timing line (is the binary new enough? BOLD_TIMING)\n" unless $used;
  printf "%-18s %9s %9s %9s %5s\n", "phase (ms)", "p50", "p90", "max", "n";
  for my $k (@names) { my @s = sort { $a <=> $b } @{ $col{$k} || [] }; next unless @s;
    my $p = sub { my $r = int($_[0] * @s + 0.999999); $r = 1 if $r < 1; $s[$r - 1] / 1000 };
    printf "%-18s %9.2f %9.2f %9.2f %5d\n", $k, $p->(0.5), $p->(0.9), $s[-1] / 1000, scalar @s; }
  printf "runs %d, helperd events joined %d (events dir: %s)\n", $used, $matched, $events;
' "$TMP" "$N" "$EVENTS"
