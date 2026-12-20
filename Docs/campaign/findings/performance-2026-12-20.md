# AL editor and test performance, 20 December 2026

In the editor profile on a 2,500-file fixture, finding two references took
9.3 ms at the median, down from 507 ms. The daemon answered repeated
catalog queries faster in a separate debug build because those queries
no longer read every AL file.
Requests that need current source still pay for finding edits on disk.

These are development comparisons on a shared Linux machine. Each experiment
isolates a different change. Times are wall-clock milliseconds unless marked
CPU. The editor tests use native stdio without the Microsoft bridge. They
exclude Zed rendering, network calls and Business Central. With ten samples,
the nearest-rank p95 is the slowest observation.

## Editing in a running server

Each build served 20 warm requests per row in two processes. The runs used
the editor profile in the order before, after, after, before. The changes
from `89bc21a7` through `726f4b64` narrow the files searched for references,
reuse syntax paths and keep an incremental parse for edits.

| Request | Before median | After median | Before p95 | After p95 |
| --- | ---: | ---: | ---: | ---: |
| Procedure references, 2,500 files | 507.4 | 9.3 | 927.6 | 16.5 |
| Edit to 14 references, 2,500 files | 388.4 | 38.7 | 687.5 | 116.1 |
| Full semantic tokens, 4,176 lines | 812.2 | 137.6 | 1,382.6 | 513.7 |
| Three local references, 4,176 lines | 51.5 | 2.6 | 105.0 | 9.0 |
| Edit near the end to hover, 4,176 lines | 154.1 | 182.4 | 506.0 | 295.8 |

The two builds agreed on 956 timed results per build and another 807 pairs
when the servers alternated requests. All 174 responses after edits matched
fresh parses. Each build handled 20 cancellations. Small workspaces showed
mixed results. In 12 files the median hover time rose from 1.26 to 1.35 ms.
All 82 additional hover pairs matched. In a single-core repeat, the median
time after an edit near the end rose from 125 to 146 ms, while CPU time
fell from 90 to 70 ms. Two runs on four cores favored the newer build.
A separate run on four cores measured time waiting for a CPU. In the
slowest edit, the new build took 643 ms of wall time and 132 ms of process
CPU time. Its busiest thread waited 391 ms to run. The original trials had
no scheduler counters, so we cannot attribute each slow response to a cause.

In a separate 320-local-procedure fixture, an edit near the end let the
parser reuse only two of 321 unchanged procedures. The grammar has two ways
to parse a local declaration while recovering from a missing `end`. An
experimental grammar reused all 321 but rejected `Event.Subscribe();`.
Other variants changed the parse tree after edits or broke assignments split
by compiler directives. The release keeps the existing grammar.

### First CodeLens request

The first request after initial diagnostics used to resolve calls in every
file. With `249b0d25`, the server checks which files could contain the
procedure names and asks the same resolver about each possible call.
Names that need special handling still get the full search.

| Matched first request | Before | After | Before CPU | After CPU |
| --- | ---: | ---: | ---: | ---: |
| 100 files, five external callers | 361.2 | 9.7 | 185.2 | 6.7 |
| 2,500 files, no external callers | 6,939.6 | 9.6 | 5,199.7 | 8.7 |

Each first request is one observation. The larger case is selective. Only
the active file mentioned either procedure. Common names can match many
files. The median of five requests after edits fell from 36.6 to 16.4 ms
in that project. All 24 paired responses and a separate sequence of 143
lenses matched the previous resolver.

A separate change in `425b856a` corrected that resolver. In the same sequence
of 143 lenses, 37 counts changed as expected and the other 106 stayed the
same. Two calls to overloads with zero and one argument now count once each.
Navigation also found the declaration at all 13 cursor positions in a name
with an escaped quote, up from zero. A later safety check in `8df8c530`
stops a rename that could leave an unresolved caller behind. CodeLens
omits a zero when calls to those overloads cannot be counted reliably.

### When every file mentions the name

A second fixture put the same name in all 400 files. There were 199 external
callers, one local call and 200 tables with the name in a comment. The server
had to check every file. Both builds returned counts of 200 and zero on all
24 paired requests. In two runs with launch order reversed, the first query
took 443 and 711 ms before the change, and 415 and 234 ms after it.

The ten warm queries had a median of 1.62 ms before and 0.61 ms after.
Ten queries after an edit had a median of 10.47 ms before and 8.41 ms after.
The slowest edit rose from 18.05 to 23.80 ms, and median process CPU time
after edits rose from 5.42 to 5.87 ms. The name filter saves little work
when every file is a candidate.

### Replacing the procedure index

With the syntax tree already parsed, `776bcf8a` groups overloads in a hash
map and keeps their source order. The table shows median process CPU time
for 12 samples per build, alternating the two builds in pairs. The synthetic
methods have distinct names and empty bodies. Each sample checks the number
of names, their order and the last declaration.

| Methods | Before CPU | After CPU |
| ---: | ---: | ---: |
| 1 | 0.007 | 0.008 |
| 100 | 0.55 | 0.37 |
| 1,000 | 19.0 | 7.2 |
| 2,500 | 78.6 | 11.3 |

## Running tests

`e7e46fe8` indexes declarations once per parse and binds fresh globals for
each test. In one codeunit with 1,000 test methods, this eliminated 1,000
copies of the 52,052-byte source. The figures below are three-run medians
for `TestSession::run` in the test profile, excluding discovery.

| Methods | Before | After |
| ---: | ---: | ---: |
| 100 | 105 | 40 |
| 500 | 2,070 | 599 |
| 1,000 | 8,810 | 999 |

### Choosing local or server execution after edits

`d6bd9549` reuses graph inputs when declarations stay the same. For each
of ten cycles, the daemon saw an unrelated comment edit, a new `Commit()`
call and the removal of that call. The first classification after each
change had to agree with the expected route and reasons. The regression
test also compares the result with a fresh workspace.

| Debug build, 10,000 files | Before median | After median | Before p95 | After p95 |
| --- | ---: | ---: | ---: | ---: |
| Comment | 8,328 | 3,339 | 12,387 | 4,389 |
| Add `Commit()` | 9,781 | 4,104 | 18,353 | 5,626 |
| Remove `Commit()` | 9,004 | 2,937 | 15,152 | 4,441 |

At 400 files the medians fell from 601 to 117 ms for the comment and from
580 to 124 ms for the new call. These timings include disk refresh. With
ten samples the nearest-rank p95 is the slowest observation.

## Daemon catalogs and memory

Three daemon launches per build used a private socket and one package with
128 tables. After warmup, each of 20 sequential replies per method had to
match the original result. The table gives the median of the three process
medians for debug builds `e8946e20` and `94ce9d67`.

| Files | Rules before | Rules after | Packages before | Packages after |
| ---: | ---: | ---: | ---: | ---: |
| 400 | 22.5 | 1.6 | 26.0 | 2.8 |
| 10,000 | 1,279.5 | 1.1 | 851.5 | 1.5 |

At 10,000 files, median resident memory at readiness fell from 249,004
to 170,184 KiB. Time to readiness was still 45.8 seconds, down from 50.7.
These queries run after startup. Package inventory still refreshes project
settings and package folders.

## Package loading

The comparison uses the same optimized Rust build settings at `a8f0e734`
and `8d0adaca`. Each fixture has 16,384 symbols spread over a different
number of packages. Six samples per build follow a discarded warmup.
Checks cover package totals, object totals and lookups at five known IDs.

| Packages | Uncached load before | Uncached load after | Disk cache before | Disk cache after |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 52.4 | 46.6 | 33.8 | 38.0 |
| 8 | 126.8 | 93.5 | 82.8 | 57.6 |
| 32 | 129.6 | 44.7 | 117.5 | 43.1 |
| 128 | 502.3 | 68.1 | 316.5 | 74.3 |

The uncached test parses the archives directly. The disk cache test loads
a new index from saved symbols. With 128 packages, refreshing that populated
index took 141 ms instead of 1,834 ms. Asking for its inventory twice took
7.4 and 0.06 ms, down from 196 and 207 ms.

The five Microsoft packages in the BC 29.1 check contain different amounts
of source. Both builds resolved Customer table 18. Initial loading from the
disk cache fell from 2,743 to 787 ms. Refreshing an already populated index
rose from 792 to 936 ms, including a CPU increase from 421 to 493 ms.

A longer check used the same five packages. Each run loaded all 11,460
symbols, refreshed the index three times and read its inventory twice
after each pass. Across six runs per build, the median total fell from
8.73 to 1.83 seconds. Median process CPU time fell from 8.11 to 1.66
seconds. Both builds resolved Customer table 18 after every load.

The separate 65-package test verifies that eviction from the 64-entry
source cache cannot change the reported availability of embedded source.

## CLI and benchmark checks

Seven alternating trials of linting 64 files on a warm daemon gave medians
of 782 and 482 ms. At 16 files the figures were 188 and 185 ms. One file
took 28 and 36 ms. When a projection hides a failing audit verdict, the CLI
makes another request to recover it. The sample took 42 ms instead of 20 ms
and returned the correct failure status.

The LSP and symbol benchmarks check every timed reply for valid content
and consistent targets. The integer benchmark measures arithmetic separately
from formatting. The archive benchmark covers initial reads and repeated
access through the source cache. The [July data](../../../BENCHMARKS.md)
predates these checks.

## Published Linux binaries

The comparison below uses the Linux x86_64 downloads from
[v0.5.2](https://github.com/Brad-Fullwood/al.language.zed/releases/tag/v0.5.2)
and [v0.5.3](https://github.com/Brad-Fullwood/al.language.zed/releases/tag/v0.5.3).
Repeated requests and local test routing improved. The first complete
index of the 10,000-file project took longer.

### Daemon and test routing

Both versions ran on the same four logical CPUs. The project contained
one package and one small codeunit per file. Each of four launches per
version used fresh application caches. The table reports median wall time
in milliseconds. For rules and packages it gives the median of four runs
of 20 sequential requests each.

| Operation | 400 files, v0.5.2 | 400 files, v0.5.3 | 10,000 files, v0.5.2 | 10,000 files, v0.5.3 |
|---|---:|---:|---:|---:|
| Start to first complete package list | 56.42 | 52.70 | 4,557 | 5,525 |
| List rules again | 2.46 | 0.10 | 72.02 | 0.14 |
| List packages again | 2.31 | 0.12 | 72.80 | 0.14 |
| First test classification | 46.36 | 26.66 | 1,285 | 778 |
| Classify after an unrelated comment | 33.48 | 13.38 | 932 | 380 |
| Classify after adding `Commit()` | 33.43 | 12.62 | 925 | 377 |
| Classify after removing `Commit()` | 33.08 | 13.26 | 926 | 376 |

At 10,000 files, median resident memory at the first package reply fell
from 235,320 to 160,446 KiB. The routing rows come from two separate
launches per version with five edit cycles each. The first classification
has two observations. Each edit row has ten. The slowest comment edit
took 961 ms on v0.5.2 and 392 ms on v0.5.3. Both builds chose local
execution after a comment, Business Central after `Commit()` and local
execution after removal. The decisions and reasons matched. No test ran
against a tenant.

Three more starts per version measured when `status` reported all 10,000
files. The first reply arrived in about 12 ms on both versions and listed
zero files. The median time to the complete count rose from 5.17 to 6.72
seconds. Linux directory events showed the earlier build opening the
source root on all 60 rule requests and all 60 package requests. The new
build opened it on none of those requests. Both opened it for every
`status` request. Median warm `status` time was 74.6 and 76.8 ms respectively.

### Editor and cache

On 400 files with 199 external callers, both servers counted 200
references including the local call. The two first CodeLens requests
took 159 and 163 ms on v0.5.2, then 83 and 84 ms on v0.5.3. Across ten
edits the median was 3.42 and 3.53 ms respectively. Each version ran
first once. These requests used native stdio.

With networking disabled and a populated cache, the median interval
from launching Zed to starting the verified server was 610 ms on v0.5.2
and 520 ms on v0.5.3 across three launches per build. This includes
editor startup. It does not measure checksum time separately.
