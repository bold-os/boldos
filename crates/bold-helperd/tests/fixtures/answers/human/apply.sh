#!/bin/sh
# Fixture verify-only module: apply. Records that it ran (it must not run in a setup or a plan).
mkdir -p "$BOLD_STATE/fake"; echo ran >> "$BOLD_STATE/fake/human.ran"
exit 0
