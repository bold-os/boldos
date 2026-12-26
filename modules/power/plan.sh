# Pure: the pmset keys and wanted values for a preset. One "key value" per line.
# Sourced by apply.sh and verify.sh. No effects here.
#   server  : never sleep, no deep-sleep states, wake on LAN. Display sleeps at 10 min (a dummy
#             plug or virtual display keeps the GUI session alive; the panel itself may sleep).
#   shared  : someone's daily Mac. Prevent system and disk sleep on AC only (the scope is -c on a
#             laptop; a desktop has only AC). Leave standby, hibernate, powernap, wake on LAN alone.
#   personal: the owner's own Mac. The module runs only when the owner opts in (allow.power on); then as shared.
# A laptop never gets `-a`: see pmset_scope in ../lib/common.sh.
power_plan() {  # power_plan <preset>
  case "$1" in
    server) cat <<PLAN
sleep 0
disksleep 0
displaysleep 10
powernap 0
standby 0
hibernatemode 0
womp 1
tcpkeepalive 1
PLAN
    ;;
    shared|personal) cat <<PLAN
sleep 0
disksleep 0
displaysleep 10
PLAN
    ;;
  esac
}
