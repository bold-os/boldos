#!/bin/sh
# Red when the answers' value was recorded and is "on": the disk does not match the choice.
v=$(cat "$BOLD_STATE/fake/filevault" 2>/dev/null || echo none)
if [ "$v" = on ]; then
  printf '{"module":"filevault","check":"state","want":"on","got":"off","ok":false,"detail":"FileVault is Off."}\n'; exit 2
fi
printf '{"module":"filevault","check":"state","want":"info","got":"off","ok":true,"detail":""}\n'
