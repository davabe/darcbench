# Local prerequisites for external transfers

## What went wrong

On a Linux guest with loopback only, strict preview accepted a transfer when
the system trust store was empty. Adding a usable CA left the preview green
even though no interface could carry external traffic. The first real run
stopped during TLS setup. With the CA present it stopped at name resolution.
No packet could leave the guest.

## What changed

When a transfer is selected, preview and execution build the same TLS
configuration from the host store. They also check Linux interface flags.
An administratively enabled non-loopback interface qualifies regardless of
its name, physical or virtual origin, IP family or default route. An
unreadable interface listing cannot establish readiness. Neither check
resolves an endpoint or initiates a network connection.

The ordinary policy warns and allows partial work. The strict policy
requires both prerequisites before starting any module. A successful
preview makes no claim about routing, DNS, carrier, the remote certificate
chain or the endpoint. Real measurements still check the connection.

## Offline exercise

The x86-64 Linux guest had two emulated CPUs, 5 GiB of RAM, ephemeral
storage and no emulated NIC. Only loopback was configured. The guest ran
the static candidate directly as UID 1000 and UID 0. PHP and Node were
absent from every supported path. A single public CA supplied the second
trust-store condition. The test used explicit Quick module lists.

| Plan | Conditions | Runs | Doctor exit | Run exit | Evidence |
|---|---|---:|---:|---:|---|
| Web, PHP and Node, strict | Ordinary user and root | 2 | 2 | 1 | No module started |
| PHP and Node | Ordinary user and root | 2 | 0 | 1 | Two failed attempts each |
| Network only | User without CA, user and root with CA | 3 | 0 | 1 | Local warning and one failed attempt each |
| Network only, strict | Same three conditions | 3 | 2 | 1 | No module started |
| Web, PHP and Node | Ordinary user and root | 2 | 0 | 0 | Seven Web metrics and two failed attempts each |

For every case the harness compared the JSON response to the saved bundle,
checked the preflight event, counted module starts and independently
verified the copied bundle and event stream. All twelve signatures,
recordings and score recomputations checked out. Ten verdicts were invalid
and two were Custom. A valid signature is possible on a failed attempt.

These tests exercise admission, failure reporting and evidence handling.
They provide no throughput or calibration evidence. The portable regression
in `scripts/e2e.sh` points the preview at an empty trust store. The unit
suite covers missing, unreadable, loopback, down and virtual interfaces.
