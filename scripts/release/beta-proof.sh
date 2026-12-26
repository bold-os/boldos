#!/bin/sh
# scripts/release/beta-proof.sh: what `release.mts promote` needs to know about a Mac on the beta feed, as one JSON object on stdout.
# Read only: it writes nothing and starts no feed check. Run it as root ON the beta Mac, by any road, for example
#   ssh <mac> sudo sh -s < scripts/release/beta-proof.sh > proof.json
# It holds no secret and no name of the Mac or its owner. promote judges it (scripts/release/rings.mts, `judgeProof`).
#
#   beta-proof.sh --digest DIR   one hash over every file in DIR and its path. promote runs it on the package's payload.
set -eu
PATH=/usr/bin:/bin:/usr/sbin:/sbin
digest() { (cd "$1" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 shasum -a 256 | shasum -a 256 | cut -c1-64); }
if [ "${1:-}" = --digest ]; then digest "$2"; exit; fi
B=${BOLD_PROOF_CLI:-/usr/local/bin/boldos}
LIB=${BOLD_PROOF_LIB:-/Library/BoldOS}
STATE=${BOLD_PROOF_STATE:-/Library/Application Support/BoldOS}
die() { echo "beta-proof: $1" >&2; exit 1; }
url=$(head -n 1 "$LIB/anchor/feed_url") || die "cannot read $LIB/anchor/feed_url"
case "$url" in *[\"\\]*|'') die "the feed URL is not a plain URL" ;; esac
accepted=$(cat "$STATE/update/feed-accepted.json") || die "cannot read feed-accepted.json: run it as root"
status=$("$B" status --json) || die "boldos status failed"
events=$("$B" events --since 2d --id update.step --limit 5000 --json) || die "boldos events failed"
# One event is one line. Only the feed checks: the commit and the version are in the status.
checks=$(printf '%s\n' "$events" | grep '"id":"update\.step"' | grep '"step":"check"' | paste -s -d , -) || checks=""
payload=$(digest "$LIB/current/") || die "cannot read the files of the running release"
printf '{"format":"boldos.beta-proof/1","read_at":"%s","feed_url":"%s","payload":"%s","accepted":%s,"status":%s,"checks":[%s]}\n' \
  "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$url" "$payload" "$accepted" "$status" "$checks"
