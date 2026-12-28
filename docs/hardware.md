# Hardware for a BoldOS Mac

This page says what BoldOS needs, what it was tested on, and what helps in a real home. It names product classes,
not brands, and has no affiliate links. Each claim carries a tag:

| Tag | Meaning |
|---|---|
| `[tested]` | Run on the test Mac: one Apple silicon Mac of the Mac mini class, 12 cores, 16 GB, macOS 27. |
| `[code]` | Read in the code of this repo. Not run on a Mac for this page. |
| `[unverified]` | General knowledge or a guess. Check it before you buy. |

## The Mac

- **Apple silicon only.** The installer is arm64 only and its preinstall refuses an Intel Mac
  (`scripts/release/pkg/preinstall`, `distribution.xml.in`). `[code]` Intel support is not built and not tested.
- **macOS 26 or later.** The floor is `MIN_MACOS_MAJOR` in `scripts/release/pkg/names.sh`. `[code]` Almost every
  real run was on macOS 27. `[tested]` **No service starts on macOS 26 with a release up to 0.1.91:** its s6 needs macOS
  27 (`_pipe2`). The build now checks every program against the floor (`docs/parts/update.md`, step 7).
- **A desktop is the first target.** A Mac mini or Mac Studio has only AC power, so BoldOS sets power options with
  `pmset -a`. `[code]` (`modules/lib/common.sh`, `docs/parts/modules.md`)
- **A laptop is supported with less.** BoldOS detects the battery and uses `pmset -c` only, so sleep stays on while
  on battery. `[code]` One setup answer, the preference `laptop.use` (`stationary | portable`, default `auto`, which is
  portable), says whether the MacBook stays plugged in; only a stationary one gets the `battery` module (a charge
  limit). `[code]` **Not built:** closed-lid running (clamshell) and using the battery as a UPS. A laptop with its lid
  closed, as a server, is not tested. `[unverified]` (`docs/parts/modules.md`, "Presets and chassis")
- **Restart after a power failure.** The `boot` module sets `autorestart` for the `server` preset and leaves it
  alone for the `shared` preset (`modules/boot/apply.sh`). `[code]` It does not read the chassis for that.
- **The appliance profile ran on a real Mac with each preset.** `[tested]` `shared` and `personal` run on two Macs. `server`
  was set up on one real Mac (macOS 27.3, 2026-12-26), and `boldos verify` passed after a restart too. The workstation profile is not run on a real Mac (`docs/parts/profiles.md`).

## Memory (RAM) and local models

- **All real runs used 16 GB.** `[tested]` The thresholds of the resource guard and the lifeboat were measured
  there. Their owner is `Thresholds::default()` in `crates/bold-lifeboat-contract/src/rules.rs`
  (`docs/parts/guard.md`, `docs/parts/lifeboat.md`).
- **8 GB works in the code, but is not tested.** The memory ballast is at most one tenth of RAM
  (`boldos/src/pcballast.rs`), and some limits scale with the RAM size. `[code]` Expect little room for a model next
  to the system. `[unverified]`
- **Guidance, not a measurement:** a local model has to fit in memory with room to spare. A rule of thumb is the
  model's file size plus a few GB for the system, the BoldOS services and the context cache. `[unverified]` Start
  with 16 GB for a small model (a few billion parameters) and 32 GB or more for a mid-size one. Check the real size
  of the model that you want with `ollama list`.
- **A model that is too large is the main way to hurt the Mac.** BoldOS has a last-resort memory killer for this,
  the lifeboat. `[code]` It is a safety net, not a plan. Size the model so that the lifeboat never fires. Before a
  model load, ask `boldos room` (`docs/parts/room.md`).
- **Disk:** models are large. The pinned `ollama` build alone is about 190 MB before any model
  (`catalog/components.json`). `[code]` Keep free space well above the models that you pull. A full disk was one of
  the ways the test Mac panicked. `[tested]`

## Power: a UPS

- A Mac mini idles at a few watts and peaks near 25 to 60 W, so a small UPS runs it for a long time. These are
  reported figures, not measured here. `[unverified]`
- A USB-connected UPS lets macOS shut down cleanly at a set battery level (`pmset -u haltlevel ...`). BoldOS does
  **not** set this. `[code]` Setting it yourself is outside BoldOS.
- Not checked: whether a given UPS talks to macOS through `pmset` or needs other software. `[unverified]`
- A UPS does not replace the power-cut test, which shows that the Mac comes back by itself after a cut.

## Power: a smart plug for power-cut tests

- BoldOS has a survival test: `boldos survive pre`, a reboot, then `boldos survive`. The real reboot case
  passed on the test Mac. `[tested]`
- **The pulled-cord case has not run.** It needs a person or a smart plug.
- A smart plug that cuts and restores mains power on command lets an agent or a script run the test without a
  person. Pick one that you can switch from a local API, not only from a vendor cloud. `[unverified]`
- Apple silicon Macs are reported to ignore "start up after a power failure" in some cases. `[unverified]` So run
  the cord test on your own Mac before you trust it. Do not put the UPS behind the plug: the UPS hides the cut.
- A plug has a power limit. A Mac mini fits. Check the plug's rating for a Mac Studio. `[unverified]`

## External drives

- **Read `docs/parts/guard.md` (the wear monitor) first.** One Mac that ran external USB SSDs hit an APFS-on-USB
  journal wedge: a walk of the volume while writes were running hung every writer. So the BoldOS wear monitor reads
  whole-disk device counters only and never walks a volume. `[code]`
- **Rules that follow:**
  - Put the models, the databases and anything that writes all day on the **internal** SSD.
  - Use an external drive for backups or cold files, not for the hot data of a running service.
  - Do not run a heavy scan (Spotlight, a recursive `find`, a virus scan) on an external volume while a service
    writes to it. `[unverified]` This follows from the cause of the wedge. It is not reproduced here.
  - Prefer Thunderbolt to USB where you can. `[unverified]` The wedge is known for USB only.
- **SMART may be missing.** Many USB bridges do not pass SMART through. BoldOS then reports the write volume only
  (`crates/bold-helperd/src/wear.rs`). `[code]` The external-disk path of the wear monitor is tested only with
  synthetic input, not with a real external disk.
- Time Machine: the `backup` module checks that a destination exists and how old the last backup is. `[code]`
  Whether a backup target must be internal is not decided here.

## A KVM for the last-resort door

- The last-resort door is a way to reach the Mac when SSH, the network and the dashboard are all gone. You see the
  screen and send keyboard and mouse input. A small network KVM (HDMI in, USB out, a web page) does this.
- On the test Mac a KVM of this class was used for the console path and for macOS privacy prompts. The Mac accepted
  the hardware clicks. `[tested]`
- **Limits.** The KVM drives input only. It does **not** cut or restore power. Only the physical power button wakes
  a fully slept Mac, so a KVM does not replace a smart plug. `[tested]`
- A KVM sees the login window. With FileVault on, you type the password at the pre-boot unlock screen. Not tested:
  whether the KVM works through the pre-boot screen. `[unverified]`
- Put the KVM on its own network port and give it its own admin password. It is a full remote hand on the Mac. Do
  not expose it to the internet. `[unverified]` (general practice)

## Network

- **Wired Ethernet first.** Wake on LAN works on Ethernet only. The `power` module sets `womp 1`. `[code]` A wired
  link also avoids Wi-Fi drops. `[unverified]`
- The dashboard listens on `127.0.0.1:8480` only (`crates/bold-web`). `[code]` For remote access BoldOS detects
  Tailscale and never installs it (`docs/parts/needs.md`). Install Tailscale and sign in first.

## Home Assistant and other home complements

- **BoldOS observes Home Assistant. It does not install or manage it.** The `home` module detects an app, a
  container, a venv or a VM. It reads the version, checks that `127.0.0.1:8123` answers as Home Assistant, and
  checks that `/api/` still asks for a token. `[code]` (`modules/home/verify.sh`)
  Not built: an installer, device pairing, add-on management, Home Assistant backups.
- Home Assistant can switch the smart plug for the power-cut test, read a UPS and show the Mac's state. BoldOS
  builds none of these links. `[unverified]`
- A Home Assistant OS VM usually has its own address, and the module probes loopback only. So such a VM can read as
  "not reachable". `[code]`
- Do not put Home Assistant's data on an external USB drive (see the wedge above).

## What this page does not cover

- Intel Macs, macOS before 26, and Mac Pro class hardware. Not built and not tested.
- A price or a brand list. Check current products yourself.
- A Mac that is not on all the time: see the workstation profile in `docs/parts/profiles.md`.

Sources of the reported figures and practices: `docs/history/prior-art/best-practices.md`,
`docs/history/survival-scenarios.md`.
