#!/bin/sh
# plists.sh: the ONE source of the text of the six LaunchDaemon plists (docs/history/architecture-v0.1.md sections 3 and 5).
# Sourced, never run. Two callers render from it, so a plist can never differ between them:
#   - postinstall, on a first install (values from dscl);
#   - bold-helperd's update switch (crates/bold-helperd/src/plists.rs), from the copy in the new release
#     (libexec/plists.sh), with the values helperd was started with. It runs
#     `sh -c '. "$0"; "render_$1"' <this file> <helperd|web|supd|rootsupd|appsupd|lifeboat>` with the environment below.
# Each render_<name> writes one plist to stdout. Inputs (environment or shell variables):
#   P_OWNER_UID P_WEB_UID P_CTL_GID P_SVC_UID P_SVC_GID   the machine's ids (required: empty means a broken plist)
#   NAMESPACE APP_ID RLIB RAS                              the caller's values win; else names.sh's
#   P_PROFILE P_SVC_HOME P_SVC_ROOT                        the profile (docs/parts/profiles.md): unset or "appliance" renders
#                                                          the appliance plists, unchanged. "workstation": helperd gets
#                                                          --profile and --svc-home, --web-uid only when P_WEB_UID is set,
#                                                          and render_supd_owner is the owner-mode supervisor.
# A change to a launchd key (Nice, ThrottleInterval, limits, arguments) is made HERE, and reaches an installed box
# through the next update (the switch rewrites a plist that differs and reloads its job).
# The other names and paths (PORT, SOCKET, RDATA, RSUP_STATE, RWEB, RROOT) come from names.sh beside this file. Both callers
# source this file with $0 in that directory: postinstall is its own $0, and helperd passes this file as $0.
_p_ns=${NAMESPACE:-} _p_rlib=${RLIB:-} _p_ras=${RAS:-}
# shellcheck source=names.sh
. "$(dirname "$0")/names.sh"
NAMESPACE=${_p_ns:-$NAMESPACE} RLIB=${_p_rlib:-$RLIB} RAS=${_p_ras:-$RAS}
: "${APP_ID:=$NAMESPACE.BoldOS}"

render_helperd() {
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$NAMESPACE.helperd</string>
  <key>AssociatedBundleIdentifiers</key><array><string>$APP_ID</string></array>
  <key>ProgramArguments</key>
  <array>
    <string>$RLIB/bin/bold-helperd</string>
    <string>--owner-uid</string><string>$P_OWNER_UID</string>
EOF
  # The workstation's dashboard is optional: no web uid, no --web-uid. The appliance always passes it.
  if [ "${P_PROFILE:-appliance}" != workstation ] || [ -n "${P_WEB_UID:-}" ]; then
    printf '    <string>--web-uid</string><string>%s</string>\n' "$P_WEB_UID"
  fi
  cat <<EOF
    <string>--ctl-gid</string><string>$P_CTL_GID</string>
    <string>--svc-uid</string><string>$P_SVC_UID</string>
    <string>--svc-gid</string><string>$P_SVC_GID</string>
EOF
  if [ "${P_PROFILE:-appliance}" = workstation ]; then
    printf '    <string>--profile</string><string>workstation</string>\n    <string>--svc-home</string><string>%s</string>\n' "$P_SVC_HOME"
  fi
  cat <<EOF
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Interactive</string>
  <key>Nice</key><integer>-20</integer>
  <key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>4096</integer></dict>
  <key>StandardOutPath</key><string>$RAS/logs/helperd.stdout</string>
  <key>StandardErrorPath</key><string>$RAS/logs/helperd.stderr</string>
  <key>EnvironmentVariables</key><dict><key>BOLD_LAUNCHD_LOGS</key><string>$RAS/logs/helperd.stdout:$RAS/logs/helperd.stderr</string></dict>
</dict>
</plist>
EOF
}

render_web() {
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$NAMESPACE.web</string>
  <key>AssociatedBundleIdentifiers</key><array><string>$APP_ID</string></array>
  <key>UserName</key><string>_boldweb</string>
  <key>ProgramArguments</key>
  <array>
    <string>$RLIB/bin/bold-web</string>
    <string>--port</string><string>$PORT</string>
    <string>--socket</string><string>$SOCKET</string>
    <string>--dir</string><string>$RWEB</string>
    <string>--links</string><string>$RAS/dashboard/links</string>
  </array>
  <key>WorkingDirectory</key><string>$RWEB</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>30</integer>
  <key>ProcessType</key><string>Interactive</string>
  <key>Nice</key><integer>-20</integer>
  <key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>1024</integer></dict>
  <key>StandardOutPath</key><string>$RWEB/web.stdout</string>
  <key>StandardErrorPath</key><string>$RWEB/web.stderr</string>
  <key>EnvironmentVariables</key><dict><key>BOLD_LAUNCHD_LOGS</key><string>$RWEB/web.stdout:$RWEB/web.stderr</string></dict>
</dict>
</plist>
EOF
}

render_supd() {
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$NAMESPACE.supd</string>
  <key>AssociatedBundleIdentifiers</key><array><string>$APP_ID</string></array>
  <key>UserName</key><string>_boldsvc</string>
  <key>ProgramArguments</key>
  <array>
    <string>$RLIB/bin/bold-sup</string>
    <string>daemon</string>
    <string>--namespace</string><string>$NAMESPACE</string>
    <string>--tree</string><string>bold</string>
    <string>--state</string><string>$RSUP_STATE</string>
    <string>--root</string><string>$RDATA</string>
    <string>--s6-bin</string><string>$RLIB/current/libexec/s6/bin</string>
    <string>--registry-json</string><string>$RAS/registry/registry.json</string>
    <string>--svc-uid</string><string>$P_SVC_UID</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key><string>$RDATA</string>
    <key>PATH</key><string>/usr/bin:/bin:/usr/sbin:/sbin</string>
    <key>BOLD_LAUNCHD_LOGS</key><string>$RDATA/logs/_launchd/sup.stdout:$RDATA/logs/_launchd/sup.stderr</string>
  </dict>
  <key>WorkingDirectory</key><string>$RDATA</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Interactive</string>
  <key>Nice</key><integer>-5</integer>
  <key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>4096</integer></dict>
  <key>StandardOutPath</key><string>$RDATA/logs/_launchd/sup.stdout</string>
  <key>StandardErrorPath</key><string>$RDATA/logs/_launchd/sup.stderr</string>
</dict>
</plist>
EOF
}

# The root supervisor tree (docs/parts/supervisor.md, "The root tree"): BoldOS's OWN root jobs (the battery controller; an app
# can never put a row here). A second `bold-sup daemon`, tree `root`, with no UserName, so it and its rows run as root.
# Its own state (RROOT, root:wheel) and its own registry ($RAS/registry/root.json, which only helperd writes). `--svc-uid 0`
# makes it refuse every state-changing verb unless the peer is root, as the appliance supervisor does.
render_rootsupd() {
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$NAMESPACE.rootsupd</string>
  <key>AssociatedBundleIdentifiers</key><array><string>$APP_ID</string></array>
  <key>ProgramArguments</key>
  <array>
    <string>$RLIB/bin/bold-sup</string>
    <string>daemon</string>
    <string>--namespace</string><string>$NAMESPACE</string>
    <string>--tree</string><string>root</string>
    <string>--state</string><string>$RROOT</string>
    <string>--root</string><string>$RROOT</string>
    <string>--s6-bin</string><string>$RLIB/current/libexec/s6/bin</string>
    <string>--registry-json</string><string>$RAS/registry/root.json</string>
    <string>--svc-uid</string><string>0</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key><string>$RROOT</string>
    <key>PATH</key><string>/usr/bin:/bin:/usr/sbin:/sbin</string>
    <key>BOLD_LAUNCHD_LOGS</key><string>$RROOT/logs/_launchd/sup.stdout:$RROOT/logs/_launchd/sup.stderr</string>
    <key>BOLD_BALLAST_MB</key><string>0</string>
    <key>BOLD_PC_BALLAST_MB</key><string>0</string>
  </dict>
  <key>WorkingDirectory</key><string>$RROOT</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Interactive</string>
  <key>Nice</key><integer>-5</integer>
  <key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>4096</integer></dict>
  <key>StandardOutPath</key><string>$RROOT/logs/_launchd/sup.stdout</string>
  <key>StandardErrorPath</key><string>$RROOT/logs/_launchd/sup.stderr</string>
</dict>
</plist>
EOF
}

# The apps tree (docs/parts/supervisor.md, "The apps tree"): a third `bold-sup daemon`, tree `apps`, with no UserName, so
# it runs as root; it runs only app rows, and `bold-sup run` drops each to its app's own pool user (the row's `user` and
# `group`, which helperd's merge sets) before the exec. Its own state (RAPPS, root:wheel) and its own registry
# ($RAS/registry/apps.json, which only helperd writes). `--svc-uid 0`: only root may change state. In LABELS since step 3b
# part 3b, with an empty registry (docs/plans/2026-12-21-app-trust.md).
render_appsupd() {
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$NAMESPACE.appsupd</string>
  <key>AssociatedBundleIdentifiers</key><array><string>$APP_ID</string></array>
  <key>ProgramArguments</key>
  <array>
    <string>$RLIB/bin/bold-sup</string>
    <string>daemon</string>
    <string>--namespace</string><string>$NAMESPACE</string>
    <string>--tree</string><string>apps</string>
    <string>--state</string><string>$RAPPS</string>
    <string>--root</string><string>$RAPPS</string>
    <string>--s6-bin</string><string>$RLIB/current/libexec/s6/bin</string>
    <string>--registry-json</string><string>$RAS/registry/apps.json</string>
    <string>--svc-uid</string><string>0</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key><string>/var/empty</string>
    <key>PATH</key><string>/usr/bin:/bin:/usr/sbin:/sbin</string>
    <key>BOLD_LAUNCHD_LOGS</key><string>$RAPPS/logs/_launchd/sup.stdout:$RAPPS/logs/_launchd/sup.stderr</string>
    <key>BOLD_BALLAST_MB</key><string>0</string>
    <key>BOLD_PC_BALLAST_MB</key><string>0</string>
  </dict>
  <key>WorkingDirectory</key><string>$RAPPS</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Interactive</string>
  <key>Nice</key><integer>-5</integer>
  <key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>4096</integer></dict>
  <key>StandardOutPath</key><string>$RAPPS/logs/_launchd/sup.stdout</string>
  <key>StandardErrorPath</key><string>$RAPPS/logs/_launchd/sup.stderr</string>
</dict>
</plist>
EOF
}

# The workstation profile's owner-mode supervisor (docs/parts/profiles.md): a LaunchAgent in /Library/LaunchAgents (root-owned,
# so the owner cannot edit it), loaded in the owner's GUI session only (LimitLoadToSessionType=Aqua, the shape SPIKE-2b
# measured in docs/architecture.md). launchd offers a system-wide agent to every GUI login, so /bin/sh checks the uid
# first and exits 0 for anyone but the owner; KeepAlive is SuccessfulExit=false, so that exit keeps the job down (the
# pattern of an app's session agent, crates/bold-helperd/src/appagent.rs). For the owner it execs bold-sup, which keeps the
# pid. The rows run as the owner, and --svc-uid is the owner's uid, so only root (helperd) may change state through the
# control socket: a row cannot (boldos/src/verdict.rs). State and logs live in P_SVC_ROOT (owned by the owner).
render_supd_owner() {
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$NAMESPACE.supd</string>
  <key>AssociatedBundleIdentifiers</key><array><string>$APP_ID</string></array>
  <key>ProgramArguments</key>
  <array>
    <string>/bin/sh</string>
    <string>-c</string>
    <string>[ "\$(/usr/bin/id -u)" = "$P_OWNER_UID" ] || exit 0; exec "\$0" "\$@"</string>
    <string>$RLIB/bin/bold-sup</string>
    <string>daemon</string>
    <string>--namespace</string><string>$NAMESPACE</string>
    <string>--tree</string><string>bold</string>
    <string>--state</string><string>$P_SVC_ROOT/sup</string>
    <string>--root</string><string>$P_SVC_ROOT</string>
    <string>--s6-bin</string><string>$RLIB/current/libexec/s6/bin</string>
    <string>--registry-json</string><string>$RAS/registry/registry.json</string>
    <string>--svc-uid</string><string>$P_OWNER_UID</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key><string>$P_SVC_HOME</string>
    <key>PATH</key><string>/usr/bin:/bin:/usr/sbin:/sbin</string>
    <key>BOLD_LAUNCHD_LOGS</key><string>$P_SVC_ROOT/logs/_launchd/sup.stdout:$P_SVC_ROOT/logs/_launchd/sup.stderr</string>
  </dict>
  <key>WorkingDirectory</key><string>$P_SVC_ROOT</string>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Interactive</string>
  <key>Nice</key><integer>-5</integer>
  <key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>4096</integer></dict>
  <key>StandardOutPath</key><string>$P_SVC_ROOT/logs/_launchd/sup.stdout</string>
  <key>StandardErrorPath</key><string>$P_SVC_ROOT/logs/_launchd/sup.stderr</string>
</dict>
</plist>
EOF
}

# The lifeboat (docs/parts/lifeboat.md): root, because it signals other users' processes. Its rules, log and status live
# in $RAS/lifeboat; the rules file is its only input (helperd's lifeboat.arm / lifeboat.disarm write it). It takes
# no P_* id: its scope is in the rules file. An update to a box from before 0.1.17 creates this plist
# (crates/bold-helperd/src/plists.rs, CREATABLE).
render_lifeboat() {
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$NAMESPACE.lifeboat</string>
  <key>AssociatedBundleIdentifiers</key><array><string>$APP_ID</string></array>
  <key>ProgramArguments</key>
  <array>
    <string>$RLIB/bin/bold-lifeboat</string>
    <string>daemon</string>
    <string>--rules</string><string>$RAS/lifeboat/rules.json</string>
    <string>--state</string><string>$RAS/lifeboat</string>
  </array>
  <key>EnvironmentVariables</key><dict><key>PATH</key><string>/usr/bin:/bin:/usr/sbin:/sbin</string></dict>
  <key>WorkingDirectory</key><string>/</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Interactive</string>
  <key>Nice</key><integer>-20</integer>
  <key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>256</integer></dict>
  <key>StandardOutPath</key><string>$RAS/logs/lifeboat.stdout</string>
  <key>StandardErrorPath</key><string>$RAS/logs/lifeboat.stderr</string>
</dict>
</plist>
EOF
}
