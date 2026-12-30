# Process limits and incomplete child input

## Reproduction

Use an offline disposable two-vCPU Linux guest. Give a regular user an
empty state directory. Disable core dumps and apply a new `RLIMIT_NPROC`
only to each command being tested. Count the shell against the same UID.
Keep timeouts outside that account or use the same parent to wait and
reap. An extra timeout process can change the tested limit.

Run the following matrix with the static agent and a separate test driver
linked to the corresponding `runtime_exec` code. The driver launches a
fixed helper that waits 150 ms before it reads or replies. The interpreter
is absent in the CLI cases, so no benchmark is required for this test.

| Command | Limits | Expected behaviour |
|---|---|---|
| Child pipe driver | 2–8, 12, 20 | Check ordinary output, a complete 1,600,000-byte transfer, an ignored input and a deliberate exit 37 at each limit. |
| `doctor` | 2–8, 12, 20 | Return the plan, including the missing PHP prerequisite. |
| `run` | 2–9, 12, 16, 24 | Refuse before creating state or sign the failure and verify the events. |
| `serve` | 2–9, 12, 16 | Refuse before startup or bind loopback and exit cleanly on TERM. |

## Observations

In 66 cases the control produced ten aborts. One occurred when starting
the input writer, two during a preview, four during run startup and three
when serving the dashboard. One run had already created five files.
When the helper exited successfully without accepting the full input,
the control reported success in five trials.

The candidate returned a regular result or an error in every case. No
incomplete write became a success. With sufficient capacity a failed
command still reported exit 37 and preserved its diagnostic. Repeated
preview calls returned JSON even at the lowest tested limit. Seven
missing-interpreter failures produced signed evidence. All seven passed
offline signature, scoring and event checks with an invalid verdict.
The other four run attempts left no state. No test helper remained alive.

The limits are specific to this guest. A startup probe only samples
available capacity. Other tasks can consume it afterwards. A successful
write establishes that the pipe accepted the bytes. Workloads such as
WordPress still require a separate, valid receipt from the application.
