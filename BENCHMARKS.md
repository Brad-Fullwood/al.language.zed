# Published benchmark evidence

See the [20 December development measurements](Docs/campaign/findings/performance-2026-12-20.md)
for editor latency, test runs and package loading. Each comparison isolates a
change during development. The figures below refer to the versions shown.
The July LSP and symbol runs checked their warmup replies. They predate
validation of each timed reply, so the recorded times alone cannot show
that every query returned the expected result.

The 2026-07-26 benchmark set is a clean-commit, release-binary comparison
against the Microsoft AL toolchain shipped in `ms-dynamics-smb.al`
17.0.2273547 (`alc` 17.0.34.45391). The raw JSON and server logs are committed
under [`benchmarks/results/published/2026-07-26/`](benchmarks/results/published/2026-07-26/).

These measurements were made on a 13th Gen Intel Core i5-1345U with 12 logical
CPUs and 32 GiB RAM, running kernel `7.1.4-1-cachyos-bore-lto` (a CachyOS custom
build, not a mainline Linux release — see the `kernel`/`os` fields recorded
verbatim in [`benchmarks/results/published/2026-07-26/`](benchmarks/results/published/2026-07-26/)),
and a pinned six-package BC 28.1 symbol set.
Accuracy, package emission, and symbol-index results identify clean commit
`d21d0475651bff5597d14ec5974e2f9610ab76aa`; LSP results identify clean commit
`50d3bcc85614ee8fdd87ca2171e834181ad89d3b`.

The July accuracy figures are historical. On 12 December two runs found 6/14
with LSP. One layout rejected a clean project and still reported
`valid: true`. Exclude any run with a failed control from release evidence.
The [16 December comparison](Docs/gaps-and-future-work.md#release-v051-and-the-next-candidate)
used corrected scoring at `75a55f68` with the v0.5.1 binaries. All controls
passed. LSP found 5/14 on first publication and 13/14 after settling.
The native build found 14/14 but only rejected 13.

## Correctness gates

### Accuracy on 16 December 2026

[Case results and package hashes](Docs/campaign/findings/accuracy-2026-12-16.json) use the clean scorer at `75a55f68`,
the checksum-verified v0.5.1 Linux binaries and semantic bridge (`aec64770`),
Microsoft AL compiler 18.0.43.1464 and six pinned BC 28.x packages.
Each of 14 planted cases and the clean control has local package copies.
No project trust grant was added. This run measures detection on those inputs.
The July results above used a different compiler and a two-line tolerance.

| Detector | Exact hits | Warning only | Builds rejected | Clean control |
|---|---:|---:|---:|---|
| Microsoft `alc` | 13/14 | 0 | 13 | Pass |
| LSP first publication per file | 5/14 | 0 | n/a | Pass |
| LSP settled | 13/14 | 0 | n/a | Pass |
| Native build | 14/14 | 1 | 13 | Pass |
| Native check | 2/14 | 1 | n/a | Pass |

Only the specified code, file and line count for each engine. Object-level native
checks without a line must match the specified file and code. An unrelated
`ALN2401` on line 5 earns no credit for `AL0132` on line 7. The native build
warned on `typ_missing_return` (`ALN2210`, exit 0). Microsoft accepted that case.
A rejected build means exit 1, counted separately from a diagnostic hit.

With optional analyzers disabled, median time from opening files to the first
publication was 4.5 ms across 15 projects. Median last publication was
10.970 s. Median settlement was 11.970 s, including one quiet second after
the compiler finished and every file reported. These are single runs on a
shared machine. A later publication replaces earlier diagnostics for that file.

Missing or externally linked packages make inputs unavailable (exit 2).
A clean control with a warning, error or rejected build invalidates the run
(exit 1), as does an execution failure. A deliberate missing method in the
control failed the Microsoft, settled LSP and native build checks. All four
detectors accepted the restored control.

### July 2026 package comparison

All 60 measured native/`alc` package pairs were semantically equivalent: four
project sizes, five measured rounds after one discarded warmup, and three build
states per round. The comparator requires the exact archive entry set and
parsed JSON/XML equality, apart from narrowly tested compiler provenance,
random `ControlGUID` values, and Microsoft discovery-order nondeterminism.

## Package-build medians

Times are total wall-clock milliseconds. Each cell shows
`native / alc (alc ÷ native)`.

| Project | Files / lines | Process cold | Warm unchanged | One-file edit |
|---|---:|---:|---:|---:|
| small | 2 / 139 | 445.833 / 4,812.852 (10.795×) | 16.637 / 4,994.220 (300.188×) | 18.363 / 4,842.070 (263.686×) |
| medium | 40 / 2,476 | 454.177 / 4,787.268 (10.541×) | 29.532 / 4,733.969 (160.300×) | 31.071 / 4,556.994 (146.664×) |
| large | 200 / 12,316 | 516.013 / 4,951.148 (9.595×) | 69.169 / 5,158.778 (74.582×) | 68.983 / 4,910.091 (71.178×) |
| XL | 800 / 49,216 | 648.166 / 5,298.640 (8.175×) | 230.612 / 5,884.777 (25.518×) | 248.858 / 5,412.046 (21.748×) |

`process cold` resets all in-process state and package indexes, but does not
claim an OS page-cache flush. Backend order alternates by round, both arms see
the same staged packages and project input, and every sample records load.
Microsoft exposes only total time; native phase telemetry is published
separately rather than compared with that opaque total.

## LSP medians

The same stdio JSON-RPC client drove both servers on the 40-file medium project.
Each request had one discarded warmup and 10 measured samples without a
protocol error. The July harness recorded the result count only for the
warmup. It cannot establish whether every timed response contained data.

| Measure | Native `al-lsp` | Microsoft EditorServices |
|---|---:|---:|
| Cold ready | 2,020.928 ms | 5,646.605 ms |
| Completion | 0.567 ms | 10.014 ms |
| Hover | 0.137 ms | 0.365 ms |
| Definition | 0.070 ms | 0.241 ms |
| Document symbols | 0.235 ms | 1.273 ms |
| Workspace symbols | 0.473 ms | 6.840 ms |

Native cold-ready waits for a real semantic `CodeAnalysis` call to finish
before probes; it is not the earlier phase-one diagnostic time. Microsoft
cold-ready includes its required active-workspace handshake, project-ready
event, active-document request, and first project diagnostic. The native server
completed standard shutdown and exited 0. Microsoft completed the shutdown
request; the client then sent `exit` and closed stdin, but the host did not
terminate within three seconds, so the harness records its explicitly scoped
forced termination.

## Symbol-index diagnostic

The native-only symbol benchmark ingested six packages and 11,799 symbols in
692.546 ms cold; seven fresh-daemon warm recalls had a 483.382 ms median.
Each query had six measured searches. Medians ranged from 2.924 ms to
11.488 ms. Only the warmup had a recorded result count. Microsoft exposes no equivalent isolated index API, so no comparative
ratio is claimed.

Full methodology, qualifications, exact binary/package hashes, samples, and
reproduction commands are in [`benchmarks/FINDINGS.md`](benchmarks/FINDINGS.md),
[`benchmarks/README.md`](benchmarks/README.md), and the published raw results.
