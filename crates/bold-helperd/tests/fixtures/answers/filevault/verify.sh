#!/bin/sh
# Fixture module filevault: verify. Green once an apply recorded a value, and also before (the answers are not known yet).
printf '{"module":"filevault","check":"value","want":"info","got":"%s","ok":true,"detail":""}\n' "$(cat "$BOLD_STATE/fake/filevault" 2>/dev/null || echo none)"
