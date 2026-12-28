# Compute: what each Mac is for

`boldos compute` shows each of your Macs: what you say it is for, and what it measures now. `boldos compute where` says which
one fits a job. Both only read. They start no job, book nothing and change nothing. This is step 1 of section 12 in
`docs/plans/2026-12-21-compute.md`. Holds and lending are not built.

```sh
boldos compute                                              # every Mac
boldos compute where --kind soak --hours 72 --ram 8 --disk 40 --needs sip-on
boldos compute facts                                        # only this Mac; needs no sheet
```

`where` prints the Macs that fit, best first, and for each other Mac the one rule or fact that excludes it. Exit 0: at least
one fits. Exit 5: none fits now. Run it as yourself: with `sudo` it refuses. It checks the whole time the job takes, not only its start.

## The sheet: you write it

One file for each Mac, `~/Library/Application Support/BoldOS/compute/<name>.json`, on the Mac where you ask:

```json
{
  "about": "My laptop. It travels.",
  "ssh": "laptop",
  "available": "22:00-08:30",
  "can_leave": true,
  "needs_power": true
}
```

| Key | What it says |
|---|---|
| `about` | Your words. An agent reads them when no rule covers its case. |
| `ssh` | The host for `ssh`, as in your ssh settings. Its key must be known already. `local` is this Mac; only one sheet can say that. Without `ssh` nothing is answered, unless the sheet says `never`. |
| `available` | `always`, `never`, or a window in that Mac's own time. Without it the Mac is not available. |
| `good_for`, `never` | Kinds of job. Without `good_for` every kind is good. |
| `can_leave` | It can go away at any moment: only for jobs that can run again. |
| `needs_power` | Only on mains power. |
| `reserve_ram_gb`, `reserve_disk_gb` | What a job must leave for you. |
| `disks` | The volumes a job may use, by mount point. Without it: the startup disk only. |
| `tags` | Your own words for `--needs`, for example `like-a-customer`. |
| `order` | A low number is a better choice. Without it: 50. Then the Mac with the most free cores is first. |
| `draft` | The keys that an agent wrote and you did not confirm. |

- **A draft can only take a Mac away.** While `available` is a draft, the Mac is not available. A drafted `tags` or `disks` opens
  nothing, and BoldOS does not log in to a drafted `ssh`.
- A key or a value that BoldOS does not know is an error, and nothing is answered. A misspelled rule must not read as no rule.
- The sheets hold private words. They stay in your home folder, and BoldOS sends them nowhere.

## The kinds

| Kind | Hours without `--hours` | Can run again |
|---|---|---|
| `build`, `gate`, `test` | 1 | yes |
| `vm-test` | 2 | yes |
| `batch` | 4 | yes |
| `release-test` | 3 | no |
| `rig` | 8 | no |
| `soak` | 72 | no |

`vm-test` also needs Apple silicon and a free place: macOS runs two macOS VMs at most.

## The facts: measured, never typed

Each call asks every Mac at once: `crates/boldos-cli/src/compute_facts.sh` runs here, and over your own ssh on the others.
**BoldOS does not have to be installed there**, and a Linux box answers too. It reads the chip, cores, memory, load, macOS version,
SIP, Xcode, Rust and Node, the power source, the running macOS VMs, and for each volume the free space, encryption and file owners.

- A Mac with `available: never` is not asked at all: no login there.
- A Mac that does not answer in 25 seconds, or asks for a password, is not available. `boldos compute` shows its last facts
  with their age.
- What cannot be read counts as not available, never as good.
- `--needs` can stand more than once; all of them count. It takes `macos`, `linux`, `arm64`, `sip-on`, `sip-off`, `macos-27`, `macos-27.3`, `xcode`, `rust`, `node` and your tags.
- An answer from another Mac is data. BoldOS keeps only the known keys, and it can change no rule.

## Limits

- The count of running VMs also has Linux VMs that use Apple's Virtualization framework. It can be too high, not too low.
- It is one look. Two agents can get the same answer and take the same Mac: there is no hold yet.
- "Free cores" is the 1-minute load against the cores. It is a rough figure and only orders the Macs; it excludes none.
- It does not ask `boldos room` on the other Mac. Ask it there before a heavy job.
- `boldos mcp` does not have it: the read uses your ssh keys, and the MCP server asks only the helper.
