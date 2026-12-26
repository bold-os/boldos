#!/bin/sh
# agents: verify. Observe only. Which agent tools the owner has: Claude Code, Codex, agent-deck, simslim, and an
# Ollama the owner installed (BoldOS's own Ollama is the catalogue app; `verify apps` checks it).
# Privacy rule (architecture decision 7): a probe reports presence, the path and running. It never opens a config, a
# key, a transcript or a log of these tools, and it never runs them (no `--version`: a run can start an update).
# Every line is info: the needs list (`boldos needs`) reads them, and a tool that is absent is not a failure.
# Usage: verify.sh [--preset server|shared|personal]
set -u
here=$(cd "$(dirname "$0")" && pwd)
. "$here/../lib/common.sh"
. "$here/../lib/probe.sh"
parse_args "$@"

# tool <check> <label> <running names> <path>...: present (with the first path found) or absent.
tool() {
  _c=$1 _l=$2 _p=$3; shift 3
  _f=""
  for _x in "$@"; do
    # A path under the home folder is printed as ~/..., so no user name is printed.
    case "$_x" in "~"/*) _real="$(user_dir)${_x#\~}" ;; *) _real="$(rootfs)$_x" ;; esac
    [ -e "$_real" ] && { _f=$_x; break; }
  done
  if [ -n "$_f" ]; then
    # shellcheck disable=SC2086
    emit_info agents "$_c" present "$_l found at $_f; running: $(proc_running $_p)"
  else
    emit_info agents "$_c" absent "$_l not found"
  fi
}

tool claude_code "Claude Code" "claude" "~/.local/bin/claude" "~/.claude/local/claude" /opt/homebrew/bin/claude /usr/local/bin/claude
tool codex Codex "codex" /Applications/Codex.app "~/.local/bin/codex" /opt/homebrew/bin/codex /usr/local/bin/codex
tool agent_deck agent-deck "agent-deck" "~/.local/bin/agent-deck" "~/go/bin/agent-deck" /opt/homebrew/bin/agent-deck /usr/local/bin/agent-deck
tool ollama Ollama "ollama Ollama" /Applications/Ollama.app /opt/homebrew/bin/ollama /usr/local/bin/ollama
# simslim (third party, MIT): `boldos sim run --slim` calls it (docs/parts/sim.md). BoldOS never installs or runs it here.
tool simslim simslim "simslim" /opt/homebrew/bin/simslim /usr/local/bin/simslim "~/go/bin/simslim"
finish
