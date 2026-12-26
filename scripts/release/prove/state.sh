# In the VM: one line that prove-vm.sh waits on: <update state> <installed> <last result> releases/<current> mes=<v> procs=<n> hub=<up|down> jobs=<n>
R="/Library/Application Support/BoldOS"
g() { sudo -A plutil -extract "$2" raw -o - "$R/$1" 2>/dev/null || echo -; }
# The state of an open switch (switching, soaking) is only in helperd's answer, not in update/status.json (since 2026-12-24).
# Not `boldos update`: that asks the feed, and each answer moves the next automatic check away.
U=$(boldos status --json 2>/dev/null); u() { printf %s "$U" | plutil -extract "data.update.$1" raw -o - - 2>/dev/null || echo -; }
jobs=0; for j in helperd web supd rootsupd lifeboat; do sudo -A launchctl print "system/co.boldos.$j" 2>/dev/null | grep -q 'state = running' && jobs=$((jobs + 1)); done
echo "$(u state) $(u installed) $(u last.result) $(readlink /Library/BoldOS/current || echo -) mes=$(g receipts/app-mes.json component.version) procs=$(pgrep -f 'components/mes/' | wc -l | tr -d ' ') hub=$(nc -z -G 2 127.0.0.1 8495 2>/dev/null && echo up || echo down) jobs=$jobs"
