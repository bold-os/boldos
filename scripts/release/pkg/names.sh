#!/bin/sh
# names.sh: BoldOS's names and fixed paths for the shell. Sourced, never run. POSIX sh, assignments only.
# The Rust side is crates/bold-proto/src/paths.rs; crates/bold-helperd/tests/paths.rs sources this file and fails
# when a value here differs from it. lib.sh and plists.sh source this file; build-pkg reads it.

NAMESPACE=co.boldos                  # the launchd namespace: the reverse of boldos.co (D7)
# The namespace before 2026-12-16. postinstall moves a Mac off it (migrate_namespace); preinstall, safe_path and
# uninstall still know it, so a Mac installed before the change can be moved or removed.
OLD_NAMESPACE=com.boldos
LABELS="helperd web supd rootsupd appsupd lifeboat"   # the LaunchDaemons, by short name, in bootstrap order
HELPER_JOBS="deadman deadman.update survive-post"   # jobs helperd loads for a while and removes

RLIB=/Library/BoldOS                         # code: releases, current, previous, bin/, components/
RAS="/Library/Application Support/BoldOS"    # helperd's state root
RDATA=/var/boldos                            # the data root: _boldsvc's home and the supervisor's root
RSUP_STATE=/var/boldos/sup                   # the supervisor's state (supd's --state)
RWEB=/var/boldos-web                         # _boldweb's home and the dashboard's working directory
RROOT=/var/boldos-root                       # the root supervisor tree's state root (root:wheel; a sibling of RDATA, not inside it,
                                             # because _boldsvc owns RDATA and could swap a directory of root's there)
RAPPS=/var/boldos-apps                       # the apps tree's state root (root:wheel; app rows, each as its app's own user;
                                             # docs/parts/supervisor.md, "The apps tree").
RRUN=/var/run/boldos                         # helperd's runtime directory
SOCKET=/var/run/boldos/helper.sock           # helperd's socket
PORT=8480                                    # the dashboard, on 127.0.0.1
RCLI=/usr/local/bin/boldos                   # the CLI's link on PATH
RAPP=/Applications/BoldOS.app                # BoldOS.app, copied from the release by postinstall

# The ids of BoldOS's hidden accounts (docs/parts/pkg.md, "The account ids"). A new user or group takes the lowest free
# id in ID_MIN-ID_MAX: above 500, away from 200-400, where Apple adds system accounts in a macOS update. An install
# made before keeps its ids in OLD_ID_MIN-OLD_ID_MAX; scripts accept a role account in either block. The app user
# pool's accounts are POOL_PREFIX<n> (_boldapp1, _boldapp2, ...), in the same block.
ID_MIN=900
ID_MAX=999
OLD_ID_MIN=200
OLD_ID_MAX=400
POOL_PREFIX=_boldapp

# The install floors. preinstall refuses below them; build-pkg writes them into the Installer's distribution.xml, the
# Welcome pane and BoldOS.app's Info.plist (their @MIN_MACOS@ and @MIN_FREE_GIB@).
# This file is the Apple silicon package's. For the Intel package (BOLD_ARCH=x86_64) build-pkg writes a copy with
# PKG_ARCH=x86_64 and MIN_MACOS_MAJOR=$MIN_MACOS_MAJOR_INTEL, and that copy ships (docs/parts/intel.md).
PKG_ARCH=arm64
MIN_MACOS_MAJOR=26
MIN_MACOS_MAJOR_INTEL=12
MIN_FREE_GIB=15
