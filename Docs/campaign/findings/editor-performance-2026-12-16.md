# Editor and daemon timings, 16 December 2026

The comparison uses local debug binaries from `aec64770` and the performance branch on shared
Linux hardware. All times are in milliseconds unless the heading says otherwise. Arrows run
from baseline to changed build. The generated projects were on tmpfs with 100 files per
directory, the manifest range 50100 through 99999, one codeunit per file and three workers
each for Tokio and Rayon. The measurements include protocol overhead and contention. The
host ran other builds during these samples. They do not predict release latency.

## F1. Local references

After document symbols, definition and hover on the first file, request references at the
assignment to `Counter`, including the declaration. All 17 replies per case named just
`Test0.al` at zero-based positions (4, 8), (6, 8) and (7, 13). Distinct names change only
the locals in the other 2,499 files. A glibc counter in the benchmark process measured
malloc, calloc and realloc calls in the server, including background work. The counts are
approximate and include protocol handling. Cold means the first reference query.

| Local names | Cold ms | Median of 16 warm requests | Cold allocation calls | Mean calls per warm request |
|---|---:|---:|---:|---:|
| Repeated | 526.53 → 1.09 | 349.38 → 1.24 | 914,409 → 1,130 | 308,339 → 3,498 |
| Distinct | 60.99 → 1.10 | 79.92 → 1.15 | 215,077 → 1,315 | 185,572 → 3,082 |

The uninstrumented 2,500-file run recorded 319.85 → 1.44 ms warm with repeated names.
The cancellation test interrupts a procedure search at file 3 of 31 and checks that the
next uncancelled request visits all 31.

## F2. Concurrent free-ID requests

Request three free codeunit IDs in one MCP session. After the first call, time 16 more
individually and five groups of eight calls concurrently. Each group returned the same
result as the first call, including the expected number of used IDs.

| Files | One request | Eight requests elapsed |
|---:|---:|---:|
| 20 | 4.05 → 4.08 | 39.73 → 9.76 |
| 400 | 15.53 → 15.87 | 197.92 → 45.01 |
| 2,500 | 82.54 → 103.90 | 625.41 → 187.54 |
| 10,000 | 216.69 → 296.39 | 1,571.64 → 752.82 |

A separate trace at 2,500 files recorded 26 walks for 57 requests. The 17 sequential calls
each did a walk, and the 40 overlapping calls shared nine walks. The medians below cover
the 16 warm sequential requests. The query measures the ID calculation and the serialization
measures conversion of the resulting report to a JSON value. Transport framing and client
round trips are outside those two measurements.

| Manifest and launch | Package folders | Source traversal and staging | Index delta | ID query | Serialization |
|---:|---:|---:|---:|---:|---:|
| 0.041 | 0.033 | 28.590 | 2.330 | 13.842 | 0.041 |

On a second 10,000-file fixture, four fresh sessions ran in baseline, changed, changed,
baseline order. Single-call medians were 482.02, 472.58, 283.70 and 292.64 ms respectively.
The eight-call medians were 2798.99, 1400.83, 938.64 and 2911.52 ms. Sharing reduced elapsed time
for the groups. Single-call measurements varied too much to claim an improvement.

## F3. Watched file bursts

Open `Test0.al` and request hover five milliseconds after reporting every other file as
changed. The idle median covers ten requests. The remaining medians cover five batches
each, first without disk changes and then appending a comment per file each round.
Every timed hover returned a value. A follow-up hover need not wait for publication.

| Files | Idle | Unchanged | Edited | Follow-up | Slowest edited after |
|---:|---:|---:|---:|---:|---:|
| 400 | 0.61 → 0.45 | 93.99 → 0.80 | 50.13 → 0.85 | 0.74 → 0.94 | 69.23 |
| 2,500 | 0.29 → 0.33 | 300.17 → 18.90 | 395.06 → 22.78 | 0.74 → 0.58 | 321.85 |
| 10,000 | 0.66 → 0.47 | 1,977.92 → 107.15 | 3,564.07 → 285.11 | 1.58 → 1.00 | 2,319.82 |

A separate debug trace waited for publication before the next batch. Each pair gives the
unchanged and edited median. Staging includes path checks, reading, parsing and symbol
extraction. Applying includes the editor and notification checks and index updates.

| Files | Staging | Waiting for write lock | Applying under lock |
|---:|---:|---:|---:|
| 400 | 8.838 / 80.620 | 0.013 / 0.008 | 1.742 / 31.334 |
| 2,500 | 40.630 / 544.096 | 0.008 / 0.009 | 7.572 / 128.949 |
| 10,000 | 93.240 / 1,114.779 | 0.007 / 0.007 | 23.145 / 320.017 |

Overlapping bulk notifications can still delay a reader during publication. With each
batch allowed to finish, the 10,000-file edited hover median was 75.44 ms. The settled
hover took 1.07 ms.

## F4. Running one local method

The projects include a test codeunit, ID 90000, with one arithmetic assertion in `AddsUp`.
The largest replaces one generated codeunit so the total stays at 10,000. Each row uses
one MCP session. Discard the first call for each operation and take the median of five.
The same method passed locally at every size.

| Files | Free IDs | Classify | Run method | Classify again |
|---:|---:|---:|---:|---:|
| 21 | 3.03 → 2.66 | 9.74 → 3.32 | 10.00 → 4.51 | 5.42 → 2.51 |
| 401 | 18.70 → 23.00 | 79.56 → 23.47 | 96.91 → 22.12 | 87.03 → 21.86 |
| 2,501 | 105.25 → 98.30 | 497.71 → 42.33 | 908.74 → 37.06 | 770.82 → 36.09 |
| 10,000 | 520.08 → 265.66 | 2,704.88 → 252.03 | 1,454.18 → 203.50 | 2,518.06 → 96.21 |

Append a comment to an unrelated codeunit, classify and run again. Then add `Commit()`
to the test and repeat. Both builds returned `interp` with no reasons after the comment.
Both returned `liveBc` with the same reason, “calls platform operation Commit”, on line 8
of `PerfTest.al` after the call changed. The latter run timings measure a local skip.
No tenant was contacted. The first classification pays the cost of invalidation.

| Files | Edit | First classify | Warm classify | First run | Warm run |
|---:|---|---:|---:|---:|---:|
| 21 | Comment | 12.30 → 10.71 | 6.75 → 4.16 | 8.97 → 3.91 | 11.87 → 3.70 |
| 21 | Call | 16.89 → 12.54 | 10.47 → 5.27 | 10.04 → 6.65 | 13.11 → 8.09 |
| 401 | Comment | 235.46 → 203.13 | 106.69 → 15.66 | 84.54 → 14.43 | 77.23 → 10.37 |
| 401 | Call | 209.05 → 151.70 | 105.04 → 18.18 | 82.94 → 20.10 | 125.64 → 31.15 |
| 2,501 | Comment | 2,011.39 → 378.65 | 771.71 → 25.69 | 1,282.59 → 21.88 | 745.01 → 21.77 |
| 2,501 | Call | 1,598.03 → 320.16 | 613.72 → 20.14 | 502.15 → 20.85 | 662.42 → 23.07 |
| 10,000 | Comment | 5,857.46 → 2,174.30 | 2,306.04 → 138.08 | 3,503.38 → 125.25 | 3,464.51 → 116.51 |
| 10,000 | Call | 6,542.38 → 3,360.26 | 2,969.72 → 125.90 | 3,918.34 → 87.79 | 3,044.71 → 141.37 |

A separate 2,501-file trace rebuilt routing inputs three times in 42 classifications.
The graph lookup includes rebuilding the shared graph when invalidated. The first lookup
hit an existing graph. The router uses its nodes and adds only workspace edges.

| Phase | Initial | After comment | After call |
|---|---:|---:|---:|
| Discovery | 70.535 | 51.460 | 44.643 |
| Graph lookup | 0.013 | 308.657 | 353.853 |
| Share nodes | 0.039 | 0.044 | 0.038 |
| Workspace edges | 10.335 | 9.696 | 9.482 |
| Procedure catalog | 22.411 | 21.319 | 20.467 |
| Classify requested tests | 0.303 | 0.267 | 0.310 |

The next five warm classifications took medians of 0.049 ms for discovery, 0.023 ms for
the routing input lookup and 0.702 ms for the decisions. Disk refresh still runs on every
sequential request. In the 32-file regression, repeating classification copied 101 source
texts before the change and fewer than 10 afterward.
