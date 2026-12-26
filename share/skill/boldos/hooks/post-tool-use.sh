#!/bin/sh
# BoldOS PostToolUse hook for Claude Code (docs/secrets.md, "Hooks").
#
# Claude Code pipes each tool's result here as JSON. `boldos secret hook` replaces every value the vault holds
# (secret.redact, in helperd: this script never sees a value list) and every known key pattern (gitleaks-style)
# with [secret:<name>], and prints `updatedToolOutput`. With nothing to redact it prints nothing and the output is
# unchanged. It never blocks a tool: when boldos is missing it exits 0.
#
# The BoldOS skill turns it on (its `hooks:` front matter). To run it in every session, put hooks/settings.json's
# block in ~/.claude/settings.json.
B=/usr/local/bin/boldos
[ -x "$B" ] || B=$(command -v boldos 2>/dev/null) || exit 0
exec "$B" secret hook
