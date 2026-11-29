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

| Area | Current completion evidence | State |
|---|---|---|
| AL grammar | Pinned BCApps and ALAppExtensions corpus parses 46,389/46,389 files. 25 valid and 10 invalid focused fixtures pass. Grammar crate and generator tests pass. Full proprietary-input regeneration is byte-stable | Verified |
| Generated assets and schemas | Generator-owned grammar, queries, language metadata, themes, and Zed package reproduce without drift. Schema/snippet/settings/DAP consumers are cross-checked by repository tests. Ordinary and full-regeneration CI profiles exist | Verified |
| Shared build architecture | Daemon `compile`/`package`, LSP compile, CLI, publish, and DAP route through `al_compile::build`/`BuildRequest`. Artifact selection, exact package staging, diagnostics, cancellation, timeout, and atomic handoff regressions pass | Verified |
| Compiler settings | Official-only rulesets, probing paths, analyzer statistics, incremental mode, raw options, analyzers, and `AL_DOTNET_PATH` are mapped and tested. Native behavior and backend-specific limits are explicit in settings/schema documentation | Verified |
| Native verifier | Release-binary accuracy corpus catches 14/14 isolated syntax, binding, type, and project defects with zero clean-control false positives. Malformed or incomplete workspace input is rejected | Verified |
| Native package emission | Self-contained, dependency, 19-object-kind, small-through-XL Base Application, extension, permission/profile, XLIFF, navigation, report-layout, logo, control-add-in, and resource contracts pass structural comparison against `alc` 17 | Verified |
| Native package validation | Both strict `pack-native --validate` cases pass. Official-compiler selection is explicit. Intentional provenance/GUID/discovery-order normalization is narrow, documented, and contract-tested | Verified |
| Test routing and local runtime | Classification walks resolved transitive calls/events plus lifecycle, handlers, and shared state. Unsupported platform behavior routes to `liveBc`. Pure logic and the declared workspace-record subset enforce runtime capabilities end to end | Verified |
| Coverage, snapshots, and mutation | Statement/path/CASE/loop/MC/DC accounting uses actual evaluation. File snapshot validate/diff contracts pass. Live capture/replay orchestration is explicit. Mutation runs 19 variants, reports survivors and variants it could not run, and reports a graph failure as a failure instead of “no affected tests” | Verified |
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
| Clean release hygiene | The current implementation series passed full Microsoft-extension regeneration with zero drift, Microsoft contracts, policy checks, deterministic performance audit, aliased-root platform regression coverage, and isolated editor comparison. Exact clean pushed root head `a4e7d5fe` then passed all 13 stages of `make release-dryrun` and all six jobs in [GitHub Actions run 30429227486](https://github.com/Brad-Fullwood/al.language.zed/actions/runs/30429227486) | Verified |
| Publication | Grammar head `f26b067` and superproject head `a4e7d5fe` are clean, pushed, remotely reachable, mergeable, and green in [AL-Tree-Sitter#2](https://github.com/Brad-Fullwood/AL-Tree-Sitter/pull/2) and [al.language.zed#26](https://github.com/Brad-Fullwood/al.language.zed/pull/26), respectively | Verified |

## External service contract

| Profile | Required evidence | State |
|---|---|---|
| Live Business Central | One declared tenant/environment must complete repository-fixture package upload/install, native DAP attach and control loop, and (after the TestRunnerHub client exists, see `testing-01-live-bc-dev-tests-endpoint-invented.md`) an exact `liveBc`-routed test and snapshot capture/validate/replay/diff through `make live-bc-contracts` | Blocked externally |

The live profile is implemented and strict. It carries a deterministic
publishable test project and derives the exact test and breakpoint inputs from
it. Callers may override it with a complete custom project contract. With no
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
  `nativeCheck` 2/14, and zero false positives on the clean control.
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

The repository-controlled clean-head and publication gates are verified. The
service-controlled live-BC gate remains unavailable until its explicit inputs
are supplied.
