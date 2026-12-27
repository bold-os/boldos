#!/bin/sh
# limit.sh SECONDS CMD...: run CMD, and end it with everything it started after SECONDS (exit 124). For a run on another Mac: a
# new program can hang before its first line (the mini, 2026-12-27: 45 minutes at 0 % CPU), and macOS has no timeout(1).
exec perl -e 'my $t = shift; my $p = fork; if (!$p) { setpgrp(0, 0); exec @ARGV or exit 127 }
$SIG{TERM} = $SIG{INT} = $SIG{HUP} = sub { kill "TERM", -$p; exit 143 };
$SIG{ALRM} = sub { print STDERR "limit: ended after $t s\n"; kill "TERM", -$p; sleep 2; kill "KILL", -$p; exit 124 };
alarm $t; waitpid $p, 0; exit($? & 127 ? 128 + ($? & 127) : $? >> 8)' "$@"
