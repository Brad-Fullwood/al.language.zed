# Completion Evidence Ledger

This ledger lists what has to hold before the project is release-ready. Every
internal contract below must be implemented and verified, every release gate
must pass from a clean checkout, and both repositories this project owns must be
published.

Known compatibility limits belong in
[Current Limitations](./current-limitations.md). At each one the native product
must refuse the operation or route it to the Microsoft or Business Central
backend. A limit listed there must not hide a gap in this project's own
implementation.

## Evidence states

- **Open**: implementation or required coverage is missing.
- **Audit**: implementation exists, but the required gate has not yet shown the
  complete contract holds.
- **Blocked externally**: a strict validation profile needs an external service
  or credential. The unavailable profile must return non-zero and does not
  count as passed.
- **Verified**: the current implementation passes the focused and end-to-end
  gates for its contract.

Overall release readiness remains blocked while any internal row is **Open** or
**Audit**, while publication is incomplete, or while a required deployment
environment has not supplied its contract evidence.

## Internal completion contracts

This table records the completion run at `a4e7d5fe` on 29 July 2026 and
subsequent fixture updates. Its verdicts apply to that run. The live test
capture and replay results date from 16 December, after v0.5.1. See the
[Corrections from the review of 12 December 2026](#corrections-from-the-review-of-12-december-2026).
See [v0.6.0](#release-v060) for current installation results. Earlier results are in
[Release v0.5.1 and the next candidate](#release-v051-and-the-next-candidate).

| Area | Historical completion evidence | State at the time |
|---|---|---|
| AL grammar | Pinned BCApps and ALAppExtensions corpus parses 46,389/46,389 files. 23 valid and 9 invalid focused fixtures passed in July. Two valid and one invalid fixture were added in August. Grammar crate and generator tests pass. Full proprietary-input regeneration is byte-stable | Verified |
| Generated assets and schemas | Generator-owned grammar, queries, language metadata, themes, and Zed package reproduce without drift. Schema/snippet/settings/DAP consumers are cross-checked by repository tests. Ordinary and full-regeneration CI profiles exist | Verified |
| Shared build architecture | Daemon `compile`/`package`, LSP compile, CLI, publish, and DAP route through `al_compile::build`/`BuildRequest`. Artifact selection, exact package staging, diagnostics, cancellation, timeout, and atomic handoff regressions pass | Verified |
| Compiler settings | Official-only rulesets, probing paths, analyzer statistics, incremental mode, raw options, analyzers, and `AL_DOTNET_PATH` are mapped and tested. Native behavior and backend-specific limits are explicit in settings/schema documentation | Verified |
| Native verifier | Release-binary accuracy corpus catches 14/14 isolated syntax, binding, type, and project defects with zero clean-control false positives. Malformed or incomplete workspace input is rejected | Verified at `a4e7d5fe`, corrected below |
| Native package emission | Self-contained, dependency, 19-object-kind, small-through-XL Base Application, extension, permission/profile, XLIFF, navigation, report-layout, logo, control-add-in, and resource contracts pass structural comparison against `alc` 17 | Verified at `a4e7d5fe`, corrected below |
| Native package validation | Both strict `pack-native --validate` cases pass. Official-compiler selection is explicit. Intentional provenance/GUID/discovery-order normalization is narrow, documented, and contract-tested | Verified |
| Test routing and local runtime | Classification walks resolved transitive calls/events plus lifecycle, handlers, and shared state. Unsupported platform behavior routes to `liveBc`. Pure logic and the declared workspace-record subset enforce runtime capabilities end to end | Verified |
| Coverage, snapshots, and mutation | Statement/path/CASE/loop/MC/DC accounting uses actual evaluation. File snapshot validate/diff contracts pass. Live capture and replay run on BC. Mutation runs 19 variants, reports survivors and variants it could not run, and reports a graph failure as a failure instead of “no affected tests” | Verified |
| Native diagnostics and analysis | `SetLoadFields`, ApplicationArea, tooltip, obsolete usage, architecture, transaction, audit, bulk-fix, dead-code, dependency, impact, and related whole-workspace queries are source-labelled and reject incomplete snapshots | Verified |
| Dependency and symbol engine | Package selection, exact build/index folders, both download backends, source availability/provenance, atomic extraction/index/graph publication, hot reload, invalidation, limits, and source-free declaration boundaries have focused and cross-surface coverage | Verified |
| Symbol/package performance | Six-package/11,799-symbol cold and warm smoke passes. Deterministic Criterion archive/index/lookup/completion/impact/trace/graph paths and owned-memory accounting pass. Clean-commit raw symbol and semantically gated native/`alc` package measurements are published | Verified |
| MCP contract | Generic `al_call` reaches the complete daemon catalog. Named tools do not form an allow-list. Schemas/results validate. Errors distinguish symbols, BC configuration, semantic bridge, package source, graph state, and unsupported operations. Test output carries classified/actual routing | Verified |
| Zed commands and archive | Installed archive resolves LSP/DAP/MCP sidecars. Every shipped task/runnable/CodeLens claim is cross-checked. The tasks in `languages/al/tasks.json` and the inline runnables run `al-explorer` from `PATH`, and `crates/al-test-harness/tests/extension_smoke.rs` checks that each task names an `al-explorer` subcommand | Verified |
| Zed and VS Code editor smoke | Current WASM component and grammar load in Zed. Microsoft AL extension loads in VS Code. LSP process and highlighting are visible in the isolated comparison harness. CLI archive smoke exercises binary resolution and shipped surfaces | Verified |
| DAP protocol and schema | Native initialize/launch/attach configuration, shared compile/artifact selection, breakpoints, stack/scopes/variables, evaluate, stepping, continue, disconnect, unsupported capabilities, wire variants, and schema/runtime field parity pass self-contained contracts | Verified |
| CLI and TUI parity | Every advertised top-level command is registered, reaches the shared daemon/build implementation, returns a validated structured success or failure shape, and is exercised by CLI/TUI smoke coverage | Verified |
| LSP correctness | Document mutation/version/generation handling, diagnostics, navigation, edits, commands, shutdown, malformed input, stale state, and long-runtime daemon transport regressions pass. Hover and definition cases assert concrete results | Verified |
| Documentation accuracy | README, feature pages, settings, schemas, CLI/daemon/MCP catalogs, benchmarks, and limitations have been checked against current registrations and runtime wiring. Benchmark claims link clean raw evidence and distinguish phase-one diagnostics, semantic readiness, and forced Microsoft teardown | Verified |
| Dependency and automation policy | `cargo-deny` advisories/bans/licenses/sources pass. All repository shell scripts pass ShellCheck. Root and grammar workflows pass Actionlint/YAML parsing | Verified |
| Clean release hygiene | The July implementation passed full Microsoft-extension regeneration with zero drift, Microsoft contracts, policy checks, deterministic performance audit, aliased-root platform regression coverage, and isolated editor comparison. Exact clean pushed root head `a4e7d5fe` then passed all 13 stages of `make release-dryrun` and all six jobs in [GitHub Actions run 30429227486](https://github.com/Brad-Fullwood/al.language.zed/actions/runs/30429227486) | Verified at `a4e7d5fe`, corrected below |
| Publication | Grammar head `f26b067` and superproject head `a4e7d5fe` are clean, pushed, remotely reachable, mergeable, and green in [AL-Tree-Sitter#2](https://github.com/Brad-Fullwood/AL-Tree-Sitter/pull/2) and [al.language.zed#26](https://github.com/Brad-Fullwood/al.language.zed/pull/26), respectively | Verified at `a4e7d5fe`, corrected below |

### Corrections from the review of 12 December 2026

The review covered `release/0.5.0` at `3d6fbb21`. Its findings and their
fixes are in [review-2026-12-12.md](./campaign/findings/review-2026-12-12.md).

- **Native verifier (B1, R7).** Both build paths accepted invalid programs. The
  B1 fix is in v0.5.1, and the native build still accepts 320 of the 2,754
  conversion pairs `alc` refuses. On the planted defects R7 measured LSP 6/14 twice, and
  in one package layout the clean control was rejected while the script still
  exited 0 with `valid: true`. A run with a failed clean control is no
  accuracy evidence. The R7 fix is not in v0.5.1.
- **Native package emission (B2, B5, B6, B7).** Packages exported the inactive
  preprocessor branch, left out resources and manifest fields, and differed
  from `alc`'s package. Fixed in v0.5.1 with the limits in the ledger rows.
- **Test routing and local runtime (T1).** Selecting a codeunit and one of its
  methods ran only the method. Fixed in v0.5.1.
- **Profiling (D5).** An empty or invalid CPU profile passed as a successful
  analysis. Fixed in v0.5.1, and the live step passed on 15 December.
- **Clean release hygiene and publication.** `make release-dryrun` now has 22
  stages and CI on a push has ten jobs. The 13-stage run and the six-job CI
  run above are results for `a4e7d5fe` only.

## Release v0.6.0

[GitHub released v0.6.0](https://github.com/Brad-Fullwood/al.language.zed/releases/tag/v0.6.0)
at `805bb214` on 31 December 2026. All [10 CI jobs](https://github.com/Brad-Fullwood/al.language.zed/actions/runs/53019793167)
and [13 release jobs](https://github.com/Brad-Fullwood/al.language.zed/actions/runs/53024936783)
passed. The macOS CI job needed a second attempt because GitHub had no free
machine for the first.

On Linux x86_64, the released files replaced the local development copy.
`al-lsp --check-task-cli` reported matching versions, and Field Journey
found the assignment, `Validate` call and page action in the release notes'
example. The editor was not opened with this build. The
[plugin tests](../plugin/TESTING.md#release-v060-31-december-2026) cover the
download pin.

## Release v0.5.4

[GitHub released v0.5.4](https://github.com/Brad-Fullwood/al.language.zed/releases/tag/v0.5.4)
at `cc7df614` on 20 December 2026. All [10 CI jobs](https://github.com/Brad-Fullwood/al.language.zed/actions/runs/50582329878)
and [13 release jobs](https://github.com/Brad-Fullwood/al.language.zed/actions/runs/50585050905)
passed. The clean checkout passed all 22 release checks and 36 Microsoft
toolchain tests.

- On Linux x86_64, Zed installed the tag, downloaded the tools and reopened
  offline. A separate profile refused a damaged bridge offline and repaired
  it online. Both the language server and AL Tools in the local editor
  matched the downloaded binaries.
- The first hover over an ambiguous call took two seconds and returned
  nothing on both versions. On the next five requests, v0.5.3 displayed
  `None` each time and v0.5.4 left the hover empty. Zed still showed
  `PostEntry(N: Integer)` on a known call and refused the ambiguous rename.
  Parameter hints followed all 20 changes to the setting.
- Zed resolved Customer table 18 and reported AL0132 on a missing method.
  The corrected project compiled. An inline test ran in the selected app
  when two apps used the same codeunit ID.
- Native build flagged 14 of 14 defects and rejected 13. The missing
  return produced a warning. Editor diagnostics caught five initially
  and 13 after analysis settled. The clean control passed.

### Indexing repeated procedure names

With 10,000 files that each declared `Work`, the median time to index all
files fell from 9.45 seconds on v0.5.3 to 1.22 seconds on v0.5.4. With
a different four-character procedure name in each file, the medians
were 1.32 and 1.42 seconds respectively.

The test used the Linux x86_64 downloads, four CPU cores and three new
daemon processes per version and project. It checked status every 200 ms
until the server reported all 10,000 files and objects. The projects
differed only in procedure names. The [release record](./campaign/findings/release-status-2026-12-20-v0.5.4.json)
includes the individual timings. The [plugin tests](../plugin/TESTING.md#release-v054-20-december-2026)
cover the download pin.

Live Business Central tests, interactive debugging and the Zed gallery
lifecycle were outside this patch check.

## Release v0.5.3

[GitHub released v0.5.3](https://github.com/Brad-Fullwood/al.language.zed/releases/tag/v0.5.3)
at `ea563a23` on 20 December 2026. All [10 CI jobs](https://github.com/Brad-Fullwood/al.language.zed/actions/runs/50571515677)
and [13 release jobs](https://github.com/Brad-Fullwood/al.language.zed/actions/runs/50573333368)
passed. The workflow ran the packaged tools on each of the five platforms.
All 22 local release stages and 36 Microsoft toolchain checks passed.
After an interruption during the WebAssembly build, checks resumed at
stage 18 on the same clean revision.

1. On Linux x86_64, Zed installed the tagged checkout, downloaded its
   tools and reopened offline. In a separate profile, changing one byte
   of the bridge prevented offline startup. With network access, Zed
   repaired the cache and launched the server. All six files matched the
   release archive.
2. With five Microsoft packages and compiler 18.1.43.24897, Zed showed
   Customer table 18 and AL0132 on a missing method. The corrected
   project compiled. The inline test ran in the selected app when two
   apps used the same codeunit ID.
3. On the accuracy fixture with six packages and compiler 18.0.43.1464,
   native build flagged all 14 defects and rejected 13. The missing return
   produced a warning. The editor flagged five on its first response and
   13 after analysis settled. The compiler rejected 13. The clean control
   passed. The narrower native check flagged two.

[Release status](./campaign/findings/release-status-2026-12-20.json)
records the counts. See [plugin verification](../plugin/TESTING.md#release-v053-20-december-2026)
and [measurements on the published binaries](./campaign/findings/performance-2026-12-20.md#published-linux-binaries).

If two overloads take the same number of arguments, rename can refuse
the operation and the compiler bridge can show `None` on hover. This
release did not repeat the live Business Central or interactive debug
checks. The gallery lifecycle remains open in [issue 40](https://github.com/Brad-Fullwood/al.language.zed/issues/40).

## Release v0.5.2

[GitHub released v0.5.2](https://github.com/Brad-Fullwood/al.language.zed/releases/tag/v0.5.2)
from `1440f47b` on 16 December 2026. All [10 CI jobs](https://github.com/Brad-Fullwood/al.language.zed/actions/runs/49904140334)
and [13 release jobs](https://github.com/Brad-Fullwood/al.language.zed/actions/runs/49909530786)
passed. The release workflow ran the packaged server and two CLI searches
for each of the five archives. [Plugin checks](../plugin/TESTING.md#release-v052-16-december-2026)
cover provenance, hashes and the download pin.

1. In a clean Linux x86_64 profile, Zed installed the tagged checkout through
   **Install Dev Extension**, downloaded the release and started the server.
   With networking disabled it started the same build from cache.
2. A second profile started with a partial download and an incomplete
   version directory. Zed recovered and ran the server. Both profiles had
   the published binaries and bridge files.
3. With five Microsoft packages and compiler 18.0.43.1464, Zed showed
   Customer table 18 and AL0132 on the missing method. Removing that call
   let the installed CLI compile the project.

The gallery lifecycle remains separate in [issue 40](https://github.com/Brad-Fullwood/al.language.zed/issues/40).
The earlier accuracy measurements, live contract and interactive debugger
checks below do not establish results for this tag.

## Release v0.5.1 and the next candidate

v0.5.1 was released from `aec64770` on 15 December 2026. "Candidate" below
covers local changes since that tag. The T3 and R7 branches were merged
locally into `17f8569d`. Their measurements below predate that merge.
The plugin and replay checks ran on a separate branch. Local revision
`2a76462b` combines those changes with T3, R7, the runtime, editor and
daemon fixes. On 16 December 2026, 16 focused Rust tests passed on
`2a76462b` covering runtime replay, watched files, routing, shared scans,
download deadlines, cancellation and log privacy. No single build has
passed every row.

| Check | Revision | Command or source | Versions | Last outcome | Not covered | Next check |
|---|---|---|---|---|---|---|
| CI on push | `aec64770` | GitHub Actions run 49660374361 | Hosted Ubuntu, macOS and Windows runners | 10 of 10 jobs passed | Live BC, Microsoft contracts, full regeneration, editor journey | The same jobs on the merged candidate |
| Release build and assets | `aec64770`, tag `v0.5.1` | Release run 49667686582, `gh attestation verify`, `sha256sum -c` | Release workflow at `refs/tags/v0.5.1` | 9 assets. 8 have an attestation, `checksums.txt` lists the attested names and has none itself. The 30 files in the five archives match `binary-checksums.txt` | Running the macOS, Windows and aarch64 binaries | Repeat on the next tag |
| Complete release dry run | `aec64770` | `make release-dryrun` | v0.5.1 Makefile, 22 stages | No complete run recorded | End-to-end run, dependency policy and Microsoft contracts at this revision | Run all stages in a clean clone with submodules, then `make microsoft-contracts` |
| Compile | v0.5.1, `aec64770` | `al-test-harness/tests/native_checks.rs`, review B1 | Microsoft 29.0 packages, W1 corpus | Native checks agree on the focused cases. Native accepts 320 of 2,754 conversion pairs refused by `alc` | Unknown expression types and country apps | Rerun the conversion and corpus checks on the merged build |
| Symbol and package equivalence | v0.5.1, `aec64770` | `al-emit/tests/package_contents.rs` and `al-test-harness/tests/emit_differential.rs`, review B2, B5, B6, B7 | AL 18 | Focused comparisons passed with the limits recorded in the review | External base definitions, four translation features and a repeat of July’s 60-pair matrix | Compare the merged emitter with `alc` on the pinned fixtures |
| Accuracy corpus | Scorer `75a55f68`, integrated in `17f8569d` | `benchmarks/scripts/accuracy_bench.py`, R7 | v0.5.1 Linux binaries and bridge, `alc` 18.0.43.1464, six BC 28.x packages | Controls passed. Native detected 14/14, rejected 13. LSP detected 5/14 first and 13/14 settled | Binaries built from the integrated changes | Score the merged build and reject any failed control |
| Plugin installation | `ba266a1e` on `fix/release-replay-verification` | `plugin/tests/al-fetch-release-test.sh`, real runs in `plugin/TESTING.md` | v0.5.1 assets | Clean install, second start, wrong pin, truncated archive, killed download and three runs at once behave as described there | macOS, Linux aarch64 | Pin each new release after its tag |
| CLI installation | `8627a8ec` instructions | README released installation, `al-explorer --json search` on the test project | Linux x86_64 v0.5.1 | Empty home and isolated PATH. CLI alone failed. Whole archive passed two searches | Other platforms and Zed | Repeat from a clean machine on each platform |
| Zed extension installation | `aec64770` | README released installation, `zed: install dev extension` | v0.5.1 | Unverified. The container harness supplies managed binaries | Clean profile and Zed’s own first download, cached start and interrupted download | Install the tagged clone into an empty Zed profile |
| Gallery submission | v0.5.1 | [Issue 40](https://github.com/Brad-Fullwood/al.language.zed/issues/40) | Zed gallery | Not submitted | Distribution through Zed | Record the submission and its outcome |
| Gallery lifecycle | v0.5.1 | Zed Extensions panel | No listed version | No run | Search, install, update and uninstall | Verify each operation independently after listing |
| Actual BC fixture installation | `57597f1c` with harness changes later committed in `c68af0db` | `make live-bc-contracts`, POST `dev/apps` | CDX Sandbox 29.1.57326.59368 | Upload/install succeeded on both 16 December runs. The fixture answered live requests | No independent installation evidence for the native emitter matrix | Record the compiler and artifact digest alongside the next install |
| Live contract | `6b74cb78` plus the snapshot and contract changes, before v0.5.1 | `make live-bc-contracts` | CDX Sandbox 29.1.57326.59368 | 15 December: publish, DAP attach, snapshot (3 stops), profiling (5.8 s in a 6.0 s recording) and symbols passed. Live tests skipped | TestRunnerHub execution was absent from v0.5.1 | Run on the merged candidate |
| Live test execution | `57597f1c` with harness changes committed in `c68af0db`, integrated in `17f8569d` | `make live-bc-contracts`, recorded runs in the integration testing guide | CDX Sandbox 29.1.57326.59368 | All three test steps passed twice. First full run 8/8. Repeat 7/8, separate web service DAP attach terminated before a stop | Merged build and repeatability of web service attach | Repeat the full contract on the merged candidate |
| Interactive debugging in an editor | `aec64770` and `17f8569d` | Zed debugger, launch and attach | Editor version unrecorded | No interactive run recorded for these revisions | Breakpoints, stepping and variables in the editor | Check them in the container with the merged build |
| Snapshot replay against Microsoft's adapter | `cc76b0b4` | `replay_parity_env_zip`, `Docs/testing-guide.md` | AL extension 18.1.2842859 as the oracle | Both CDX captures matched in all four modes. See [D6 coverage](testing-guide.md#snapshot-replay-against-microsofts-adapter) | Captures with more than one snappoint line | A capture that steps across lines |
| Library registry | v0.5.1 | Review R3 | Workspace manifests | Deferred by Brad | Registry resolution and publication | Revisit only when requested |

**Earlier decision for local revision `2a76462b` (before v0.5.2).** The scorer at `3d6fbb21` was
unchanged in v0.5.1. It could report `valid: true` after rejecting a clean
project. Exclude those results.
Only count a run with successful execution and passing controls. The corrected
scorer measured released binaries. Its result cannot clear a newer build.
At that point the full dry run, fresh Zed installation, interactive debugging and repeat
live contract still needed evidence on the merged revision.
[Machine-readable status](./campaign/findings/release-status-2026-12-16.json)
records the distinction.

## External service contract

The December runs above cover different revisions. The latest full run failed
the web service attach even though the test steps passed.

| Profile | Required evidence | State |
|---|---|---|
| Live Business Central | One declared tenant/environment must complete repository-fixture package upload/install, native DAP attach and control loop, and an exact `liveBc`-routed test and snapshot capture, validation and replay through `make live-bc-contracts` | Live contract |

The live profile derives its test and breakpoint inputs from a fixture project.
Callers may override it with a complete custom project contract. With no
tenant, environment, version, and bearer token supplied, it prints `UNAVAILABLE`
and exits 2 before Cargo starts. Exit 2 reports the profile as unavailable and
is no evidence of a deployment.

Publishing the library crates to crates.io is separate from the Zed extension
release and is not one of its gates. `make crates-publish-dryrun` stays strict
and fails for a crate whose workspace dependencies are not yet on the registry.
Uploading those libraries needs a publication decision and credentials. The
self-contained release gate still validates every local package manifest.

## Evidence recorded for the completion run at `a4e7d5fe` (2026-07-29)

- Grammar crate tests: 2 passed. Generator tests: 4 passed. Repository runner:
  23 valid fixtures, 9 invalid fixtures (two valid and one invalid fixture were
  added on 2026-08-12), BCApps 35,855/35,855,
  ALAppExtensions 10,534/10,534, total 46,389/46,389.
- `scripts/check-release-hygiene.sh --full-regenerate` regenerated from
  `ms-dynamics-smb.al` 17.0.2273547 and returned byte-stable output before
  rerunning the complete grammar corpus.
- `make microsoft-contracts` passed without skips: live semantic bridge,
  semantic CLI harness, two native validation cases, three emitter
  differentials including Base Application resources, and five built-in editor
  contracts.
- Accuracy corpus: native build 14/14, `alc` 13/14, LSP 4/14,
  `nativeCheck` 2/14, and zero false positives on the clean control. R7 later
  showed that this script could report a valid run with a failed control.
- Clean emitter matrix at `d21d0475`: six rounds per size, one discarded, four
  sizes, three build states, 60/60 measured native/`alc` artifact pairs
  semantically equivalent. Raw inputs, samples, load, phase timings, ratios, and
  package comparisons are published under
  `benchmarks/results/published/2026-07-26/`.
- Symbol smoke: six packages and 11,799 symbols. Cold ingest, seven warm recalls,
  and all five searches returned structured results. Its clean raw result is
  published alongside the emitter data. The deterministic Criterion audit
  exercised every archive/index/query path and printed owned memory accounting.
- Clean LSP head-to-head at `50d3bcc8`: the native leg completed a real semantic
  analysis before probes and exited 0 after standard shutdown. Both legs
  produced ten non-empty, error-free measured samples for completion, hover,
  definition, document symbols, and workspace symbols. Microsoft completed
  protocol shutdown but required the explicitly recorded forced-termination
  fallback.
- Root workspace tests, root Clippy with `-D warnings`, 43 Zed extension host
  tests, release WASM build/component validation, and CLI/TUI/MCP/archive smoke
  passed at `a4e7d5fe`. The isolated Zed/VS Code comparison passed at
  implementation head `673a3761`. The three subsequent fixes were confined to
  live-fixture shell portability and regression-tested atomic executable
  staging.
- The full native workspace suite also passed with `TMPDIR` deliberately routed
  through a symlink alias. macOS then passed the same suite after project-wide
  source discovery was unified with the workspace index and package-cache tests
  were made to assert their documented canonical identity.
- `make release-dryrun` passed all 13 stages on `a4e7d5fe`. The full regeneration
  profile was byte-stable, and ShellCheck, root/grammar Actionlint and YAML
  parsing, cargo-deny advisories/bans/licenses/sources, the Criterion
  archive/index/query graph audit, and `make microsoft-contracts` also passed.
- Grammar branch `agent/complete-grammar-corpus` is clean, pushed, remotely
  reachable through draft PR #2, and green at `f26b067`. Superproject branch
  `agent/complete-project` is clean, pushed, remotely reachable through draft PR
  #26, and all six exact-head CI jobs are green at `a4e7d5fe`.
- The checked-in live fixture builds through the native emitter, its exact test
  classifies as `liveBc`, generated-profile preflight passes without an external
  project, unsafe tenant values fail before network access, and a missing live
  tenant/token still returns exit 2. No live tenant check is recorded as passed.

- Reproducibility follow-up on the Microsoft profile: `make microsoft-contracts`
  passed at `a4e7d5fe` but was not reproducible from an arbitrary environment.
  It aborted at `check-record-methods` whenever `AL_TOOL_PATH` named the
  `microsoft.dynamics.businesscentral.development.tools` dotnet tool rather than
  the VS Code extension (provenance read as `unknown` and an identical 81-method
  catalog was reported as drift), and `semantic_bridge` measured whichever
  `al-lsp` an earlier `cargo test --workspace` had left resident, so it failed
  from a warm working tree. Both are fixed and covered by tests. The profile now passes
  end to end, including the Base Application differential against `alc`
  17.0.2273547 with an external BC 28.2 symbol set.

At `a4e7d5fe` the repository and publication gates passed. The July run
lacked the inputs for the live BC gate.
