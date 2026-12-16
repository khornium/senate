# Hosted session resource ablation on macOS

Run `scripts/perf/hosted-hibernation.sh` from a macOS development machine.
It creates temporary profiles, builds the Darwin counter reader and starts
a fake Claude harness under real terminal hosts. A mock Senate server and the
daemon run in the integration test process. The test checks that the old TUI
PIDs disappear, each native ID survives and no prompt is typed. The shell
fixture has no model endpoint. Model requests and generated tokens are zero
by construction. The separate shared Codex fixture asserts zero turn starts
and interrupts.

The table records one run on Apple silicon. Each size gets a fresh harness
in the same test process. The resident, hibernated and restored rows are
successive snapshots. A resident or restored seat contributes a host and
one TUI. This fixture has zero separate MCP and Codex backend processes.
The process total includes the test runner. All byte columns use MiB.
SQLite includes the sidecar files. CPU time and wakeups are cumulative
counters for the sampled processes, so the set of contributors changes
across stages. They cannot establish idle CPU savings. The restored snapshot
is a simultaneous population measurement. It can miss transient launch peaks.

| Seats | Stage | Processes | Footprint | RSS | FDs | SQLite | CPU ms | Idle wakes | Interrupt wakes |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 0 | resident | 1 | 13.63 | 59.19 | 19 | 0.52 | 910.9 | 6 | 252 |
| 0 | hibernated | 1 | 13.63 | 59.19 | 19 | 0.52 | 911.3 | 6 | 252 |
| 0 | restored | 1 | 13.63 | 59.20 | 19 | 0.52 | 911.6 | 6 | 252 |
| 1 | resident | 3 | 26.19 | 91.50 | 43 | 0.58 | 974.0 | 6 | 268 |
| 1 | hibernated | 1 | 16.78 | 62.36 | 24 | 0.63 | 979.0 | 6 | 263 |
| 1 | restored | 3 | 26.16 | 91.47 | 43 | 0.67 | 1025.5 | 12 | 286 |
| 5 | resident | 11 | 64.35 | 208.72 | 127 | 0.91 | 1377.7 | 33 | 432 |
| 5 | hibernated | 1 | 17.30 | 63.12 | 32 | 1.30 | 1555.6 | 18 | 433 |
| 5 | restored | 11 | 65.13 | 209.80 | 128 | 1.60 | 1777.9 | 19 | 496 |
| 20 | resident | 41 | 205.60 | 650.03 | 442 | 3.28 | 4523.0 | 147 | 1834 |
| 20 | hibernated | 1 | 17.34 | 66.81 | 76 | 4.18 | 6036.9 | 71 | 1505 |
| 20 | restored | 41 | 208.14 | 652.25 | 457 | 4.18 | 6675.4 | 72 | 1619 |
| 30 | resident | 61 | 303.21 | 945.95 | 652 | 4.18 | 11316.8 | 239 | 4087 |
| 30 | hibernated | 1 | 17.77 | 70.66 | 82 | 4.19 | 13952.6 | 141 | 3267 |
| 30 | restored | 61 | 303.79 | 948.64 | 666 | 4.20 | 14880.7 | 142 | 3445 |

The 30-seat hibernated footprint minus the zero-seat hibernated footprint
divided by 30 is 141 KiB per seat. This estimate includes test-runner
allocation, connection pools and caches. It is sensitive to run order.

## Concurrent wake

Elapsed milliseconds from a common start through the restore response.
Nearest-rank percentiles within one burst are descriptive. The small
sample counts make p99 equal to the maximum.

| Seats | p50 | p95 | p99 |
| ---: | ---: | ---: | ---: |
| 1 | 545 | 545 | 545 |
| 5 | 581 | 588 | 588 |
| 20 | 643 | 663 | 663 |
| 30 | 696 | 732 | 738 |

The independent question fixture measured 927 ms from mock server append
through receipt by a fresh Claude inbox, including the simulated resume hook
and test observation overhead. These measurements do not predict real model
latency. There are three physical configurations in this experiment. It does
not attribute separate savings to the TUI, dedicated app-server and MCP.
