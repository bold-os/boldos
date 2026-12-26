#!/bin/sh
# tokens: verify. Observe only. Which token sources exist, and whether the owner's token store exists.
# Privacy rule (architecture decision 7): it tests that a folder or a file exists. It never lists, opens or reads a
# transcript, a session file or the store. The counting is the owner's own `boldos tokens scan` (docs/parts/tokens.md).
# Every line is info: the needs list (`boldos needs token-tracking`) reads `store`.
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
. "$here/../lib/probe.sh"
parse_args "$@"

u=$(user_dir)
# Claude Code: one config folder per account (~/.claude, ~/.claude-<name>), each with projects/.
n=0
for d in "$u/.claude" "$u"/.claude-*; do [ -d "$d/projects" ] && n=$((n + 1)); done
if [ "$n" -gt 0 ]; then
  emit_info tokens claude_code present "Claude Code transcript folders: $n (folder test only; never opened here)"
else
  emit_info tokens claude_code absent "no Claude Code transcript folder"
fi
if [ -d "$u/.codex/sessions" ]; then
  emit_info tokens codex present "Codex session folder found (folder test only; never opened here)"
else
  emit_info tokens codex absent "no Codex session folder"
fi
if [ -e "$u/Library/Application Support/BoldOS/tokens/files.json" ]; then
  emit_info tokens store present "the owner's token store exists; boldos tokens shows it"
else
  emit_info tokens store absent "warn: no token store yet; run boldos tokens scan as the owner"
fi
finish
