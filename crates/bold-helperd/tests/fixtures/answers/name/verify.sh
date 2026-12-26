#!/bin/sh
# Fixture module name: verify. Green once an apply recorded a value, and also before (the answers are not known yet).
printf '{"module":"name","check":"value","want":"info","got":"%s","ok":true,"detail":""}\n' "$(cat "$BOLD_STATE/fake/name" 2>/dev/null || echo none)"
