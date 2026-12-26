# scripts/release/signing.sh: the Developer ID identities for a release script, sourced (not run) by build-pkg and
# sign-feed, so both find and unlock the certificates the same way. The caller sets WORK (a work directory) first.
#
#   BOLD_SIGN_P12       Developer ID Application .p12 (password in BOLD_SIGN_P12_PASS or <name>.pass)
#   BOLD_INSTALLER_P12  Developer ID Installer .p12   (password in BOLD_INSTALLER_P12_PASS or <name>.pass)
#     Both are imported into a throwaway keychain that is deleted on exit; the user's keychain search
#     list is saved and restored. Or name identities already in a keychain: BOLD_SIGN_APP, BOLD_SIGN_INSTALLER.
#
# After it: BOLD_SIGN_APP and BOLD_SIGN_INSTALLER name the identities (empty: none), KC is the throwaway keychain (empty:
# none), and KCARG is "--keychain $KC" or empty. kc_cleanup restores the search list; the EXIT trap runs it.
#
# ---- signing keychain: a throwaway keychain for the .p12 files, so no login keychain has to be unlocked
# (an agent or CI shell cannot). The search list must keep every entry as its own argument: one quoted string
# of joined paths leaves a list with one bogus entry and no login keychain, which breaks Keychain machine-wide.
KC=""
KC_SAVED="$WORK/keychains.saved"
# The saved list is one quoted path per line: join the lines before eval, or a newline ends `set --` after the
# first entry and the shell runs the next path as a command (seen 2026-12-13 with two keychains in the list).
# shellcheck disable=SC2120 # the "$@" comes from eval set -- of the saved keychain list, not from callers
kc_cleanup() {
  [ -n "$KC" ] || return 0
  if [ -s "$KC_SAVED" ]; then eval "set -- $(tr '\n' ' ' < "$KC_SAVED")"; security list-keychains -d user -s "$@"; fi
  security delete-keychain "$KC" 2>/dev/null || true
  KC=""
}
# shellcheck disable=SC2154 # st is set inside the trap string itself
trap 'st=$?; kc_cleanup; exit $st' EXIT
trap 'kc_cleanup; exit 130' INT TERM
p12_pass() { # <p12> <explicit password or empty>: <p12>.pass or <name>.pass next to <name>.p12
  if [ -n "$2" ]; then printf '%s' "$2"; elif [ -f "$1.pass" ]; then tr -d '\n' < "$1.pass"
  elif [ -f "${1%.p12}.pass" ]; then tr -d '\n' < "${1%.p12}.pass"; else
    echo "${0##*/}: no password for $1 (set the _PASS variable or write ${1%.p12}.pass)" >&2; return 1; fi
}
kc_import() { # <p12> <password>
  P12="$1" P12PW="$2"
  if [ -z "$KC" ]; then
    KC="$WORK/signing.keychain-db"
    KCPW="$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
    security list-keychains -d user > "$KC_SAVED"
    security create-keychain -p "$KCPW" "$KC"
    security set-keychain-settings "$KC"
    security unlock-keychain -p "$KCPW" "$KC"
    eval "set -- $(tr '\n' ' ' < "$KC_SAVED")"
    security list-keychains -d user -s "$KC" "$@"
  fi
  security import "$P12" -k "$KC" -P "$P12PW" -T /usr/bin/codesign -T /usr/bin/productsign >/dev/null
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$KCPW" "$KC" >/dev/null
}
kc_identity() { # <policy> <name prefix>: the SHA-1 of the one matching identity in the throwaway keychain
  security find-identity -v -p "$1" "$KC" | sed -n "s/^ *[0-9]*) \([0-9A-F]\{40\}\) \"$2.*/\1/p" | head -n 1
}
if [ -n "${BOLD_SIGN_P12:-}" ]; then
  PW="$(p12_pass "$BOLD_SIGN_P12" "${BOLD_SIGN_P12_PASS:-}")" || exit 1
  kc_import "$BOLD_SIGN_P12" "$PW"
  BOLD_SIGN_APP="$(kc_identity codesigning 'Developer ID Application')"
  [ -n "$BOLD_SIGN_APP" ] || { echo "${0##*/}: no Developer ID Application identity in $BOLD_SIGN_P12" >&2; exit 1; }
fi
if [ -n "${BOLD_INSTALLER_P12:-}" ]; then
  PW="$(p12_pass "$BOLD_INSTALLER_P12" "${BOLD_INSTALLER_P12_PASS:-}")" || exit 1
  kc_import "$BOLD_INSTALLER_P12" "$PW"
  BOLD_SIGN_INSTALLER="$(kc_identity basic 'Developer ID Installer')"
  [ -n "$BOLD_SIGN_INSTALLER" ] || { echo "${0##*/}: no Developer ID Installer identity in $BOLD_INSTALLER_P12" >&2; exit 1; }
fi
KCARG=""
if [ -n "$KC" ]; then KCARG="--keychain $KC"; fi
