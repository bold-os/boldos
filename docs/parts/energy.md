# Energy (`boldos energy`)

BoldOS measures how many watts this Mac draws and adds that up into kWh. Measuring is on by default. The money
estimate is off by default: `boldos prefs set energy.cost on` turns it on. Until then `boldos energy` shows kWh only,
and no price is guessed or looked up. The measuring is local and private: it keeps numbers only (a minute, watts, kWh) and sends nothing anywhere.
`boldos prefs set energy.measure off` stops it.

```sh
boldos energy          # now, today, 7 days, 30 days, the projected year, the price and why
boldos energy --json   # the same, as one envelope
boldos energy run --once   # one reading, to see that the reader works on this Mac
```

`boldos energy` is a CLI-local verb that only reads (`Surfaces::local`). `boldos mcp` has it as the read tool
`energy` at Tier 0. The sampler `boldos energy run` is a CLI-local command and not a tool.

## What is read

`bold-power read` (`tools/bold-power`, Swift, no dependency, no root) prints one JSON line:
`{"watts":..,"source":..,"scope":"system","keys":{..},"t":..}`, or `{"watts":null,"reason":".."}`.

| Source | What it is |
|---|---|
| `battery:SystemPowerIn`, `battery:SystemLoad` | A laptop: `ioreg -rc AppleSmartBattery`, `PowerTelemetryData`, in mW. Both are the whole Mac. The larger sane one wins. |
| `smc:PSTR`, `smc:PDTR`, `smc:PD0R` | The SMC keys (type `flt `, watts), read through IOKit `AppleSMC`. A desktop takes the first sane one in that order. |

A value is sane when it is finite, above 0 and at most 1000 W. Zero (a Mac Studio reads 0 on `PSTR` and `PDTR`, from
macmon's source), NaN, a negative and a huge value are "no reading". The two battery values are compared and the larger
sane one wins, because on the test MacBook Pro `SystemPowerIn` read 0.56 W while the Mac drew about 40 W.

### The fallback ladder

1. `bold-power`: the system total (scope `system`).
2. `powermetrics` (Apple, root only): the CPU, GPU and Neural Engine package power. Scope `chip`, an under-count. It
   runs only when the sampler runs as root and `bold-power` has no reading. The supervised row runs as `_boldsvc`, so on
   an installed Mac this step runs only if the owner runs `sudo boldos energy run` by hand.
3. No reading: the store records nothing, and `boldos energy` shows `estimate (model table)`: Apple's idle and maximum
   wall watts for this Mac's model (`catalog/energy-prices.json`, from https://support.apple.com/en-us/103253, dated
   2026-09-21), and the kWh a year at idle. Only the Apple silicon Mac mini models that the table names and whose model
   identifier is known here are in it: M1, M2, M2 Pro, M4 and M4 Pro.

IOReport "Energy Model" counters are not used: they are chip only, and frozen on macOS 27 without a private entitlement.

## The sampler and the store

A supervisor row, `energy-sampler` (`modules/energy/row.json`), runs `boldos energy run` as `_boldsvc`. The SMC needs no
root, so no root piece is used. Every 10 s it runs `bold-power read` and integrates the watts with the real time between
two reads (a trapezoid). It adds nothing across:

- a gap of more than 5 minutes;
- a sleep (the wall clock moved more than 5 s more than the monotonic clock, which stops in sleep);
- a read that gave nothing.

So the store never extrapolates over a sleep or a reboot. The time lost is simply not counted (an under-count).

The store is `/var/boldos/energy/` (`BOLD_ENERGY_DIR`; a folder under the home on a development tree):

- `minutes.jsonl`: one line a minute: `t` (UTC seconds, the start of the minute), `wh`, `w_avg`, `w_max`, `source`,
  `scope`, `samples`. About 160 KB a day.
- `days.jsonl`: minutes older than 30 days, folded to one line a day (`t`, `wh`, `w_max`, `minutes`).

The answer of the address lookup is not in that store, because the owner cannot write there. It is in `ipgeo.json`, in
`~/Library/Application Support/BoldOS/energy/` of the person who ran `boldos energy` (`BOLD_ENERGY_DIR` moves it too; root
uses the store). It exists only if `energy.locate` is `ip`: the country and region name of the last lookup, and its time.

The row is a registry fragment, `<state>/registry/registry.d/energy.json`, written by the `energy` module's `apply`. A
module that sets `registry_fragment = true` in its manifest makes helperd rebuild the registry after a committed apply
(`txn::run`). No other module row existed before; apps did the same for their rows.

## The price

Only with `energy.cost on`. Every cost names its price source and date, and says "estimate". The order (the first that
gives a price wins):

1. `boldos prefs set energy.price <amount per kWh>`, with `energy.currency` (default: the currency of the region's
   table, else none, and the number is shown without one).
2. `energy.region`, for example `US-TX`, `US`, `DE`, `EU`.
3. Only if the owner sets `energy.locate ip`: one HTTPS lookup gives the country and region. It is kept 30 days.
4. A guess with no network: the Mac's time zone (`/etc/localtime`), then the country of its locale. A U.S. time zone
   gives the U.S. average (the state is not known), except Hawaii and Alaska.

The data (`catalog/energy-prices.json`, compiled in, with its period):

- U.S. states and the U.S. average: EIA Electric Power Monthly, Table 5.6.A, average residential price, September 2026
  (preliminary), cents per kWh. https://www.eia.gov/electricity/monthly/epm_table_grapher.php?t=epmt_5_6_a
- The 27 EU countries and the EU average: Eurostat `nrg_pc_204`, household band DC (2,500 to 4,999 kWh a year), all taxes
  and levies, EUR per kWh, 2026-S1. https://ec.europa.eu/eurostat/statistics-explained/index.php/Electricity_price_statistics

A country that is not in the table has no price. BoldOS never invents one: `boldos energy` says
`no price for <region>; set one with: boldos prefs set energy.price <amount per kWh>`, and shows kWh with no cost.

### Privacy: the address lookup

`energy.locate` is `off` by default. With `ip`, `boldos energy` runs one request to `https://get.geojs.io/v1/ip/geo.json`
(GeoJS): that sends this Mac's public IP address to a third party. The answer holds the country code and the region
name; only those are kept (30 days). The address is not stored. GeoJS's terms say nothing about commercial use or use in
distributed software, and they set no rate limit (https://www.geojs.io/tos/); the owner chose GeoJS on 2026-12-18.
ipinfo.io was checked and not used: its terms bar use "in a product or service that you sell or provide to others"
without a license, and its free Lite API has no region.

## The year

`a year` is the average draw over the measured time of the last 30 days, times 8766 hours. A minute
with few samples (after a sleep or a failed read) counts for the time of its samples. It needs one hour of measured time.
It is a projection, and it is wrong for a Mac whose load will change.

## By app

`boldos energy apps [--hours N] [--top N] [--json]` (24 hours and 15 apps unless said; the MCP tool `energy_apps`) says
which app drew the energy. It reads the CPU ledger's `en.jsonl` (`docs/parts/cpu.md`), so a Mac without the ledger has
no answer.

- Each app's Wh, average W, share of the attributed energy, and the CPU, GPU and ANE split. The average is over the
  time the rows cover, not the hours asked. What the rows' lists cut is in "all other names".
- The attributed total, then the whole Mac over the same time, from this part's `minutes.jsonl`. Only rows that the
  sampler covered at least 90 % of count, and only its `system` scope. A row covered in part is scaled up to the whole
  row.
- **The rest**: whole Mac less the apps, which is the display, memory, radios, SSD and losses. It is a subtraction, not a
  reading. With no whole-Mac data (`energy.measure` off, no sampler, or only the chip fallback) the answer says so and
  prints no rest. When the kernel's estimate is above the measured energy it says the two cannot be subtracted.
- The open power hogs and the last five closed ones (`docs/parts/cpu.md`, "Power hogs"). `boldos energy` lists them too.

The per-app figures are the kernel's estimate and are not checked against a meter.

## Versions

- The deployment target of `bold-power` is macOS 11 in `Package.swift`, and the code calls no API that is newer: the main
  port is `0`, not `kIOMainPortDefault` (macOS 12). The Xcode 27 beta that built it here will not go below macOS 12:
  the build sets `minos 12.0`. A build with an older Xcode would give 11.
- Run on a real Mac: a MacBook Pro (`MacBookPro18,2`) on macOS 27. The SMC keys on an M4 Mac mini (macOS 26.2) and on
  that MacBook Pro were measured before this feature was written (the numbers in "What is read").

## Limits and not verified

- **Not verified against a wall meter.** The SMC reads the DC side, after the power supply: the wall draw is higher by
  the supply's loss. The laptop figures are the whole Mac as the battery controller reports it.
- A Mac Studio is expected to read 0 on `PSTR` and `PDTR` (from macmon's source). Not run here. It then has no reading
  and shows the model estimate, if its identifier is in the table (it is not).
- Not run: macOS 11 to 25. Not run: the pkg install of the `energy` module, the supervised row on an installed Mac, and
  the registry reload after the module's apply. The tests cover the integrator, the sanity rule, the price order, the
  JSON shape, the preference forms and the module's scripts against a fake root.
- A rollback of the module's apply does not rebuild the registry: the row leaves at the next rebuild (an app
  install, or the next `energy` apply).
- Days are shown from the local midnight at the Mac's current time zone offset.
- The model table has five rows, for the identifiers that are known: `Macmini9,1`, `Mac14,3`, `Mac14,12`, `Mac16,10`,
  `Mac16,11`. The M5, M6 and Mac Studio rows of Apple's page are not in it.
- The dashboard does not show energy yet.
- On a laptop, energy taken from the battery can count twice: as `SystemLoad` while on battery, then again as
  `SystemPowerIn` while the battery recharges. A desktop has no battery and is not affected.

## Where the code is

- `tools/bold-power/`: the reader and its Swift tests. `scripts/release/build-pkg` builds and ships it;
  `scripts/ci.sh` tests it.
- `crates/boldos-cli/src/energy.rs`: the integrator, the store, the price, the report, the sampler loop, tests.
- `crates/boldos-cli/src/energy_apps.rs`: `energy apps`. `hogs.rs`: the fields and lines about power hogs.
- `crates/bold-cpu/src/res_report.rs` (the apps of a span), `hog.rs` and `hog_store.rs` (power hogs).
- `catalog/energy-prices.json`: the prices and the model table.
- `modules/energy/`: the module (apply writes the row, verify has `reader`, `store` and `price`); `tests/modules-energy.sh`.
- `crates/bold-helper-core/src/prefs.rs`: `energy.measure`, `energy.cost`, `energy.price`, `energy.currency`, `energy.region`,
  `energy.locate`, `energy.hogs`.
