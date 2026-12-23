# Critical CPU temperature margins on Linux

## Why a sensor-specific margin matters

Consider a package sensor with `temp1_crit = 88000`, or 88 °C.
The earlier watchdog waited for 100 °C over 30 seconds. On an Intel
package whose exposed temperature tops out at TjMax, the fixed rule
alone might never fire. No thermal stress experiment was performed.

The [Linux coretemp documentation](https://docs.kernel.org/hwmon/coretemp.html)
identifies the package channel as `temp1` with a `Package id N` label.
Its critical attribute represents TjMax. The maximum attribute represents
a recommended cooling threshold. The critical alarm can retain a past event.
The sensor reports temperature relative to TjMax and kernel reads can fail
when a reading is invalid. The driver can also estimate TjMax on older chips.

The [Linux k10temp documentation](https://docs.kernel.org/hwmon/k10temp.html)
distinguishes the Tctl cooling control signal from the physical Tdie reading.
The [Linux 6.8 driver](https://github.com/torvalds/linux/blob/v6.8/drivers/hwmon/k10temp.c#L193-L279)
reads them on separate channels and exposes the critical threshold only
on the first channel when hardware control is available. A Tdie reading on
the second channel will therefore usually have **no paired critical limit**.
Borrowing the Tctl limit would manufacture a physical temperature margin.

## Original 0.3.0-rc.1 sampling contract

[The telemetry sampler](../../crates/darcbench-inventory/src/telemetry.rs)
discovers channels when constructed. Calling `cpu_thermals()` immediately
reads the absolute values without waiting for an interval or changing CPU,
network or disk baselines. Regular snapshots use the same method.

- Select the Intel `coretemp` package channel and the AMD `k10temp` channel
  labelled `Tdie` at `temp2`. Preserve support for the existing `zenpower`
  Tdie label. Ignore individual cores, Tctl, CCD sensors and unrelated devices.
- Resolve input and critical paths using the same device directory and
  `tempN` stem. Recheck driver and channel identity and read both values on
  each observation. CPU-related thermal zones may contribute an absolute
  temperature. They supply no hwmon threshold.
- Follow the [Linux hwmon interface](https://docs.kernel.org/hwmon/sysfs-interface.html)
  for channel attributes and fault flags. Ignore a faulted or disabled
  channel. A present status file must be readable and valid. Missing optional
  status files are normal. No maximum, hysteresis, alarm or other channel's
  critical value substitutes for a missing critical limit.
- Accept integer inputs above zero through 150,000 millidegrees Celsius.
  Require a critical value between 40,000 and 150,000 inclusive. These are
  application plausibility checks to filter malformed, sentinel and
  wrong-unit limits. The kernel does not promise this range and a device
  outside it will have reduced coverage.
- Subtract each input from its own critical limit in integer millidegrees
  before taking the minimum. Convert the final margin to degrees Celsius.
  Preserve zero and negative margins. Keep the highest valid absolute
  temperature separately.

For example, one package at 85 °C with a limit of 100 °C has 15 °C remaining.
A second at 84 °C with a limit of 88 °C has 4 °C remaining. The sample
reports 85 °C and **4 °C of minimum headroom**. Subtracting the hottest
package from the lowest limit would incorrectly report 3 °C. Neither the
limit nor the identity of the hottest package can be recovered by adding
the two published values.

| Discovered package or die channels | `cpu_critical_margin_c` | `cpu_critical_margin_partial` |
|---|---|---|
| None identified | absent | false |
| Every channel has a valid pair | minimum signed margin | false |
| Some channels have a valid pair | minimum among valid pairs | true |
| All detected channels lack a valid pair | absent | true |

An absent margin means no current paired evidence. A positive partial
margin cannot establish adequate headroom on the unobserved channels.
A valid low margin remains relevant even with incomplete coverage.
Serialization omits absent margins and false coverage flags. Older
snapshots lacking both fields deserialize to those defaults and preserve
their original field set when serialized again.

### Correction for k10temp channels

The rule above selected `Tdie` only at `temp2`. The channel number depends
on the kernel. Linux 4.18 to 5.6 exposed Tdie as `temp1` and Tctl as
`temp2`. Linux 5.7 swapped them. Since
[Linux 5.15](https://github.com/torvalds/linux/blob/v5.15/drivers/hwmon/k10temp.c)
the driver creates the Tdie channel only for the few Ryzen and Threadripper
models with a fixed Tctl offset. On all other Zen processors the original
rule therefore found no sensor.

Both implementations now select `Tdie` by its label at any channel number.
Without a Tdie channel they read `temp1` when its label is `Tctl`. On those
models Tctl has no offset, so it serves as the absolute temperature. It
remains a control value: a `temp1_crit` file is ignored, the margin stays
absent and `cpu_critical_margin_partial` is true.

## Verification and limits

The `telemetry::tests::hwmon` fixtures use temporary directories. They cover
different package limits, exact and negative margins, same-device Tctl and
Tdie, missing and invalid critical files, changing identities, disabled and
faulted channels, disappearance and legacy serialization. The synthetic
Tdie critical file tests same-channel pairing when provided. It makes no
claim that stock k10temp exposes such a file.

Sampling observes what the kernel exports. Discovery cannot count packages
hidden by the system or detect newly added devices during a run. Separate
sysfs reads are not an atomic hardware snapshot. Temperatures can change
between ticks. These observations inform workload admission and cancellation.
They cannot guarantee cooling capacity or replace hardware thermal protection.


## Development extension for core-only Intel hosts

The Rust sampler retains package, die and CPU thermal-zone discovery as the
primary path. It never switches sources during a measurement. Only when
there is no such channel does the development sampler construct a core
monitor. An identified but invalid primary input cannot trigger this path.
The independently implemented Python observer also compares source mode,
channel count and limits before collection. Neither observer infers a package
temperature from core readings.

The fallback accepts only fully online, single-die-per-package topologies.
Both implementations group logical CPUs by physical package and core,
verify each SMT sibling set, and compare the multiset of sorted core IDs
per package with the one exposed by distinct coretemp devices. IDs may be
sparse. The label alone identifies the core, because some driver versions
number channels in discovery order instead of by core ID. Device order never
identifies a socket. When two packages have the same core IDs this check
cannot establish which device belongs to which physical socket. Extrema and
limits are computed per channel and are invariant to that permutation.

Discovery retains device paths, logical CPU membership and channel limits.
The fallback rechecks topology and identity every tick, at an additional
cost proportional to the number of CPUs. Reuse the sampler from run
preflight through the baseline and watchdog. Reject partial coverage,
offline or remapped CPUs, loss of readings, asserted alarms, disabled or
faulted sensors, invalid critical values, changing limits or a reached
channel maximum. Each valid channel requires a positive cooling maximum
at or below its own critical limit. No maximum substitutes for a critical
limit. Absolute and critical-margin thresholds apply independently.

| Stage | Required peak | Required minimum critical margin |
|---|---|---|
| Admission and first baseline | below 80 °C | above 10 °C |
| Running | below 85 °C | above 5 °C |

The optional `cpu_core_coverage` field carries the frozen channel count,
alarm and at_max flags. Failed coverage yields missing aggregate temperature
and margin with the partial flag set. The signed preflight identifies the
source through `cpu.core_channels`. Event verification checks this declaration,
physical count and terminal stop consistency. Existing samples without
core coverage keep their original serialization. Replaying signed aggregates
cannot reconstruct raw channels or prove adequate cooling.

The dashboard labels the hottest core separately from an ordinary temperature
reading. The signed summary retains the frozen channel count and whether any
tick reported an alarm or reached its cooling maximum. The HTML report shows
these flags even when a margin is unavailable. A completed core-only run needs
a valid margin on every signed observation. The offline verifier compares the
sensor count with the physical-core inventory. Replaying events adds the
preflight declaration and per-tick checks. The field helper also compares
the completed summary with its own preview. Original documents without the
optional field keep their original semantics.

A deployment still needs independent review, complete package checks, observer
overhead measurements and supervised validation against hardware protection
on a dedicated host. Service detection stays active. A Nextcloud snap unit
file is installation evidence only. Its presence does not prove client activity.
