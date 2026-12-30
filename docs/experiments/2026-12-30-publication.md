# When the result directory fills up

This exercise checks delivery of local evidence. Performance under
emulation has no role in calibrating scores.

## Setup

Boot an isolated Linux guest with two virtual CPUs, 5 GiB of RAM, an
initramfs and only loopback networking. Run the static x86-64 agent
as an ordinary user. Only the guest supervisor needs permission to
create and resize test mounts. Keep these changes inside the guest.

Use a fresh home per case. Initialise its signing identity before
mounting the empty results and scratch directories underneath it.
Use separate owner-only tmpfs mounts with 4 GiB each. Capture exit
statuses and stdout outside those mounts. Run
`doctor --json --profile standard --modules web.static` and use the
same plan for `run`. For the scratch check use `storage.mixed` in the
preview only. Leave all guards enabled.

## Boundaries

| Change from the control | Required observation |
|---|---|
| Agent state limited to 1 GiB | `storage.free_space`, signed refusal in the separate results directory |
| Results limited to 1 GiB | `storage.results_space`, failed bundle on stdout |
| Results limited to exactly 2 GiB | Refusal because the run also needs room for evidence |
| Scratch limited to 1 GiB | `storage.scratch_space`, with the fixture constraint |
| State and results each limited to 1 GiB | Both blocking check IDs survive in the refusal |
| Results with zero to three free inodes | `storage.results_inodes` before work starts |
| Results with exactly four free inodes | One complete published directory and three files |
| Results without a fixed inode pool | Preview passes with sufficient byte and memory budgets |

Each tmpfs root consumes one inode. To leave two available, set
`nr_inodes=3` on an empty mount. Before the change this admitted a
workload and left a signed completed bundle in an interrupted staging
directory. The CLI returned a signed failure and the index was empty.
The agent now checks the pool at admission, before another cycle
and at publication. It also writes the signed bundle last. Unit tests
occupy each destination in turn and verify the existing file survives.
Only a successful directory rename makes a result visible in history.

## Failures during a run

Start `web.static` with `--local-control`. Wait until
`status --live --json` identifies that module. In separate trials reduce
the results limit to 1 GiB or two available inodes. Check that no
directory is published. Require exit 1, a signed failed bundle, an
invalid verdict, the affected resource and all seven measurements.
Run `verify --json` on the captured document. Its exit 3 reflects the
invalid verdict. Check the signature, measurement evidence, score
recomputation and score card fields individually.

Finally combine the low results limit with an additional `--output`
file on a full tmpfs. The earlier binary returned exit 1 with zero
bytes on stdout. The updated one returns exit 1, reports the failed
export on stderr and keeps a verifiable signed failure on stdout.
Repeat with a writable destination and compare both decoded documents.
Check plain output separately for a reason, withheld scores and absence
of a link to a nonexistent report.

The rehearsal covers controlled tmpfs limits and file creation errors.
Power interruption, block device errors and enforcement of per-user
quotas on other filesystems need separate testing.
