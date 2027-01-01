# AL Language for Zed

AL Language for Zed is a native Business Central AL toolchain for Zed. The repository contains a Rust language server, debug adapter, CLI/TUI, MCP server, symbol engine, query engine, test runner, and generated Zed language package for Microsoft Dynamics 365 Business Central AL development.

[Install the Zed extension](#installation) to edit AL files.
[Add the command-line tools](#tasks-and-test-buttons) to run Zed tasks and tests.

The toolchain is available from Zed, the terminal, CI, and MCP clients. Microsoft tooling remains available where exact compiler semantics or Business Central runtime behavior is required.

> Release testing: exercise Zed editing, `al-lsp`, `al-explorer`, MCP,
> debugging, symbol downloads, native builds, and test execution on real
> Business Central projects. Report exact commands, project shape, platform,
> expected/actual result, and whether an issue also reproduces through the
> explicit Microsoft backend. [Current limitations](./Docs/current-limitations.md)
> lists the known compatibility limits, so they can be told apart from regressions.

## Why this exists

Most Microsoft AL tooling is tied to the VS Code extension, the official language server, Business Central service assumptions, and undocumented editor commands. That makes Zed integration, narrow analysis in CI, AL-aware tools for agents, and testing outside the Microsoft extension hard to build.

This project reimplements a large part of that tooling in Rust:

- AL parsing and Zed grammar integration are generated from AL language data and maintained in the bundled `tree-sitter-al` submodule.
- Workspace state is owned by `al-lsp`: file indexes, parse trees, symbol maps, package maps, document caches, insight graphs, call graphs, test discovery, and daemon command routing.
- `.app` symbol packages are read directly, with manifest parsing, `SymbolReference.json` extraction, virtual package navigation, and bounded archive safety checks. Every object reports whether navigation uses workspace source, extractable embedded source, a generated public-API outline, or identity-only metadata. When extraction fails, the object reports the representation that was returned instead.
- Symbol discovery reads an in-memory index instead of scanning packages on each request.
- Native `.app` compilation is implemented in Rust: source is syntax/project/declaration/binding verified, packaged into NAVX/ZIP `.app` artifacts, reopened for integrity checks, and atomically handed off only after all blocking checks pass.
- Business Central-specific workflows such as impact analysis, event tracing, subscriber lookup, dead-code detection, SQL anti-pattern detection, audit checks, and upgrade reports are exposed through the CLI, daemon JSON-RPC, and MCP tools.
- Batch test execution includes native interpreter paths for pure-logic codeunits and the supported workspace-record subset, with conservative routing to `liveBc` for base-app/package records, unsupported record behavior, mixed/unknown codeunits, and platform-dependent behavior. Use `--live --tenant <guid>` for `liveBc` tests. Otherwise the runner counts them as skipped.
- Zed talks to the same engine through LSP, DAP, and the `al-tools` MCP context server. The language package also ships an AL task list and inline test runnables that drive `al-explorer`, and repository contributors have extra CLI tasks in `.zed/tasks.json`.

The goal is full native implementation where that is realistic, with Microsoft compatibility and fallback where exact compiler or runtime behavior still belongs to Microsoft.

## Native Vs Microsoft-Backed

The table shows what is native and what still uses Microsoft components.

| Area | Native in this repository | Microsoft-backed or fallback |
| --- | --- | --- |
| Editor language package | Zed language config, queries, snippets, themes, grammar metadata | None at runtime, apart from source data used by the generator |
| Parsing | Tree-sitter AL grammar and Rust syntax helpers | Microsoft TextMate grammar is used as generator input |
| Language server | `al-lsp` LSP transport, workspace indexing, document store, completions, hover, definitions, references, rename, formatting, folding, symbols, semantic tokens, inlay hints, CodeLens, code actions, diagnostics plumbing | Optional altool `launchlspserver` via `al.useOfficialLsp` (partial) |
| Semantic compiler checks | Native bridge host, daemon plumbing, caching, command surfaces | .NET AL CodeAnalysis bridge and Microsoft compiler semantics |
| Build/package | Pure-Rust verifier + `.app` emitter in `crates/al-emit`: syntax, project/dependency, declaration, declared-symbol binding and package-integrity diagnostics. A tree-based binding pass reports `AL0118` (undeclared name) and `AL0132` (unknown Record member), and body checks report duplicate names, unknown types, conversions, call arity, argument types and loop control under `alc`'s codes. Each is an error only when the declarations prove it, so such a build fails with no `.app`. An expression whose type is not known is not checked, so a clean native build does not prove `alc` accepts the project. Publishing a native build needs `--allow-unverified-native`, and a debug launch needs `allowUnverifiedNative` in its configuration. Atomic artifact handoff. Daemon `compile`, LSP `al.compile`, publish, and DAP launch use `alc` when the toolchain is found and this emitter otherwise | `pack-native` always builds natively and `--validate` adds an `alc` compatibility gate. `al.useOfficialCompiler` forces `true` (alc) or `false` (native) |
| `.app` inspection and emit fidelity | Native NAVX/ZIP inspection, manifest parsing, generated `SymbolReference.json`, profile symbol references, supported-subset XLIFF/navigation/resources, control-add-in bundles, entitlements, permissions, and ALC golden tests. Parity is measured on fixtures only. The remaining differences are listed in `Docs/current-limitations.md`, and `pack-native --validate` names them for a project | Broader real-world resource shapes still require `pack-native --validate` or official `alc`. Business Central publish/runtime behavior is the final compatibility validator |
| Symbols | Native `.app` reader, symbol model, package cache, source map, composed objects, NuGet/server download orchestration | Symbol package contents and compiler output formats come from the Business Central ecosystem |
| Analysis | Native impact, event, call graph, dead code, SQL scan, duplicates, architecture lint, breaking/upgrade/obsolete/audit reports | Package-only call-site bodies cannot be recovered when Microsoft `.app` symbols do not contain source bodies |
| Tests | Native discovery, resolved transitive per-codeunit routing, pure-logic and supported workspace-record interpreters, local initialize/cleanup plus deterministic Message/Confirm/StrMenu/Hyperlink handlers, live test capture and replay, offline snapshot validation and diff, JUnit output, static call-graph and opt-in dynamic statement/path/MC/DC Cobertura coverage, and scoped mutation testing for interpreter-routed tests | Base-app/package record schemas, unsupported record/platform behavior, HTTP, UI, report, XmlPort, session, transaction, and mixed/unknown codeunits route to `liveBc` and require explicit live execution |
| Debugging | Native Zed DAP adapter mode, config conversion, compile/publish/deploy plumbing, SignalR and BC debug data mapping, snapshot capture and replay ([docs](Docs/features/snapshot-debugging.md)) | Business Central runtime/debug service remains the execution backend |
| Automation | `al-explorer`, daemon JSON-RPC, MCP server, contributor-only `.zed` tasks | None required for pure analysis. BC credentials/runtime required for publish/debug/live-test workflows |

Native coverage has limits. Where source-free dependencies, platform runtime behaviour, or
Microsoft's own semantics cannot be reproduced locally, the explicit Microsoft-backed profiles keep
compatibility.

## Caching And Build Design

This section describes how the engine avoids repeated work in real projects. Numbers appear only in
the dated benchmark report and its committed raw results.

### Cached symbol discovery

Symbols are parsed once, cached, and indexed into concurrent in-memory maps. `SymbolIndex` stores shared `Arc` entries and maintains indexes by lowercase name, kind and id, kind, extension target, package path, source path, composed object, and all entries. That makes common queries direct map lookups rather than repeated package traversal.

Package symbols are loaded in parallel, validated against a disk cache under the user cache directory, and reused when the `.app` path-derived cache key, size, timestamp, and symbol-cache schema version still match. Semantic builtins and error-code caches are keyed separately by AL toolchain version. Warm starts avoid re-reading and re-parsing large `SymbolReference.json` payloads.

### Cached analysis queries

The daemon keeps a model of the whole workspace, beyond the text open in the editor. `FileIndex` caches file text, object metadata, parse trees, document symbols, procedure definitions, event subscribers, and reverse indexes. `DocumentStore` keeps open-document text as shared strings and bounds parse-tree caching to avoid unbounded memory growth.

Queries such as definitions, references, composed objects, impact analysis, event tracing, and call graph traversal reuse those maps. Insight graphs and call graphs are cached and invalidated based on the kind of edit: body-only edits do not need the same rebuild path as object topology changes.

### Concurrent symbol acquisition

Symbol acquisition is native and parallel where it is safe:

- Existing packages are skipped instead of re-downloaded.
- NuGet downloads are deduplicated with per-package locks.
- NuGet downloads of different packages run concurrently behind a bounded semaphore.
- BC-server downloads are concurrent and payload-capped, but do not use the NuGet per-package lock/semaphore path.
- NuGet service-index metadata is cached.
- Package extraction is bounded by payload limits and archive-entry limits.
- Freshly downloaded symbols are loaded into the workspace without requiring a daemon restart.

### Less memory churn

The indexing path is built around shared ownership and bounded caches. Large file limits, archive payload limits, parse-tree LRU limits, on-demand member loading in the TUI, and `Arc<String>` document text keep editor workflows from making repeated copies or growing state without bound.

### Native Compile And Deterministic Build Loop

Builds use Microsoft's `alc` when the toolchain is found and fall back to the native Rust emitter when it is not. The native package matches `alc` on the test fixtures, and the known differences are listed in [current limitations](Docs/current-limitations.md). `al.useOfficialCompiler: true` requires `alc` and `false` forces native. Every build result names the backend that ran.

- The daemon `compile` dispatcher, LSP `al.compile`, publish path, and DAP launch compile with `alc` when the toolchain is found. Without a toolchain they use the pure-Rust verifier and `.app` emitter (no `alc`, no C# bridge) and say so.
- Native builds reject syntax errors, malformed manifests, invalid dependencies/id ranges, duplicate declarations, unresolved declared object types/targets/interfaces/SourceTable bindings, and malformed emitted packages with structured `ALNxxxx` diagnostics and exact native UTF-16 start/end ranges.
- Workspace-aware daemon/LSP/MCP builds also run the shared native `AL-NC*` semantic checks and resolved call/event-graph transaction diagnostics before emission. Available Microsoft/third-party AL bodies embedded in loaded `.app` packages participate in that graph. Error-severity findings gate the build.
- Native artifacts are staged, synced, reopened, and atomically persisted only after generated metadata parses, package identity matches `app.json`, and the exact embedded source-path set matches the verified snapshot, so a failed build preserves the previous `.app`.
- `al-explorer pack-native --validate` runs native checks first and invokes `alc` only after they pass, then names the differences between the two packages. Microsoft's compiler runs on request and stays off the default path.
- `al.useOfficialCompiler` is unset (auto), `true` (require `alc`) or `false` (force native).
- The native emitter builds the package directly from `app.json`, source files, package symbols, generated manifest data, and generated `SymbolReference.json`.
- The Microsoft compiler subprocess path is asynchronous, cancellable, and has a timeout, and the process is killed on drop.
- Analyzer-backed package diagnostics and analyzer selection belong to the Microsoft compiler path.
- The Rust-managed `dotnet alc` fallback writes output to a per-invocation temporary directory and moves it into the project root when possible.
- `.app` selection prefers the manifest-derived `{publisher}_{name}_{version}.app` rather than arbitrary directory order.
- DAP deploy uses the same package-selection logic, so launch/deploy does not publish an older `.app` left in the project root.
- The emit test suite compares native output against ALC-shaped fixtures, including semantically identical `SymbolReference.json` golden coverage for the supported project fixture. It matches JSON values and method-id hashes rather than raw zip-entry bytes, because zip timestamps make a byte comparison meaningless.

In practice the editor and CLI answer most questions from indexes already built, and compiling is a deterministic build step rather than the only way to learn about the project.

## MCP Automation

The extension registers a Zed context server named `AL Tools`, which launches `al-lsp mcp`. It uses
the binary LSP or DAP already resolved in this Zed session (the `dev/` copy or the matching
release), the same way as the two steps of the resolution order under
[Zed Integration](#zed-integration). The MCP server speaks newline-delimited JSON-RPC over stdio and
forwards tool calls into the same daemon dispatcher used by the CLI.

Zed was seen to start `al-lsp mcp` and let it index the project while the project was still in
Restricted Mode, although Zed's dialog says Restricted Mode prevents MCP server integrations.
`al-lsp` applies its own [project trust](Docs/features/project-trust.md) there: until
`al-explorer trust` records the project, the MCP server drops the project's privileged settings
and names them in its log and in the `instructions` it hands the agent. On the first tool call
it reads the project's AL files and symbol packages and looks for the AL toolchain in `AL_TOOL_PATH` and the
dotnet tool store, then in the `PATH` folders, which it reads itself without starting a program.
It skips a relative `PATH` entry and a toolchain inside the project folder. It starts no program at
startup and runs no program or assembly the project names.
The .NET bridge loads later, on a tool call that needs it, from the al-lsp install and the AL
toolchain. A tool call that builds runs `alc` without the dropped settings.

Current MCP tools:

- `al_call` - invoke any method in the shared daemon tool catalog, so every daemon method is reachable from MCP.
- `al_snapshot` - snapshot debugging: start (with optional snappoints), status, finish, list, show.
- `al_debug` - retain and drive a Business Central debug session across agent calls (`start` launches
  the session in launch style and refuses `breakOnNext` and `sessionId`. There is no `attach`
  command. The session supports conditional
  breakpoints, state, stack, locals/globals/expansion, evaluate, step, continue, history and stop).
- `al_build` - compile the project and return success, diagnostics, and `.app` path. Every tool answer has an `outcome`, and a build with errors or a red test run sets `isError`.
- `al_downloadsymbols` - download dependency symbol packages into `.alpackages`.
- `al_symbolsearch` - fuzzy-search symbols across workspace and packages.
- `al_getdiagnostics` - run diagnostics for an AL file.
- `al_runtests` - discover tests and delegate to batch routing: `Interp` and supported `InterpRecord` codeunits run locally. Set `live: true` with the tenant to run platform-dependent codeunits on BC. Otherwise they are skipped. Results include each method's classified/actual backend, local/live status, and routing reasons.
- `al_deadcode` - find unused procedures, fields, and orphaned subscribers.
- `al_sqlscan` - detect SQL anti-patterns.
- `al_entrypoints` - list procedures with no incoming calls.
- `al_trace_event` - trace publisher/subscriber event propagation.
- `al_impact` - answer "who consumes this symbol?"
- `al_suggestevent` - suggest integration event publishers to subscribe to, by tracing the call/event graph from a procedure, table, or event.
- `al_testclassify` - classify every discovered AL test by where it runs (local interpreter or live BC), with the reasons behind each decision.
- `al_testcoverage` - report conservative qualified/transitive static coverage across the workspace. Ambiguous overload targets are returned in `unresolvedCalls` and are not credited. No live BC required.
- `al_testsnapshot` - capture breakpoint-sampled variables while one exact test method runs on live BC.
- `al_testsnapshotreplay` - re-run the test recorded by a baseline snapshot on live BC and return field-level divergences.
- `al_depgraph` - build a GUID-keyed graph from the current `app.json` and loaded `.app` manifests, including implicit/transitive dependencies, missing packages, and real minimum-version conflicts, as JSON or Graphviz `dot`.
- `al_freeids` - pick the next free object ID, table field number or enum value ordinal inside the `app.json` idRanges, counting every object in the workspace and every dependency package object in the same range. A table extension's fields are checked against the base table and the other extensions of it.

The named tools match Microsoft's AL agent tools where possible and add analysis tools Microsoft's set does not have. They are shortcuts and do not limit what MCP can reach: `al_call` forwards any method and parameter object to the same daemon JSON-RPC dispatcher used by the CLI and contributor tasks. Native LSP requests and execute commands use LSP server handlers, while sharing lower-level workspace, query, build, symbol, and test code.

Every named tool advertises a result-specific MCP output schema. Tool results also carry structured
agent diagnostics when work is incomplete because package symbols, live-BC configuration, semantic
bridge enrichment, or original package source are unavailable. `al_call` has a generic result
shape because it forwards every method in the daemon catalog, each with its own result.

## Claude Code Plugin

`plugin/` is a Claude Code plugin that points Claude Code at these tools. Without
it, an agent asked where a Business Central object is defined greps the workspace
and cannot see inside a `.app` package at all. With it, the same question is a
symbol-index lookup that also covers Base Application and every other dependency.

### Install

```bash
/plugin marketplace add Brad-Fullwood/al.language.zed
/plugin install al-bc@al-language-zed
```

The plugin drives `al-lsp` and `al-explorer` and does not ship them.
`plugin/scripts/al-bin.sh` looks for both, in this order: `$AL_BIN_DIR`,
`$CARGO_TARGET_DIR/editor`, `release` or `debug` when `CARGO_TARGET_DIR` is set, a
`target/editor`, `target/release` or `target/debug` directory in an enclosing checkout of this
repository, `PATH`, then `$CLAUDE_PLUGIN_DATA/bin`. The two binaries have to
sit in the same directory, because `al-explorer` starts the daemon by looking
next to itself first.

The skill recipes use `jq` to filter results, and every recipe also works without it by dropping the `| jq ...` part.

The `SessionStart` hook runs `plugin/scripts/al-fetch-release.sh`. If `al-bin.sh --resolve`
finds both programs outside the plugin's cache, the hook skips the download. The cache
defaults to `~/.claude/plugins/data/al-bc/bin` when `CLAUDE_PLUGIN_DATA` is unset.

On Linux and macOS, automatic downloads need a plugin version that pins the SHA-256 of
`binary-checksums.txt` for the requested tag. Publishing the GitHub release alone leaves
downloads off. With a matching pin, the hook can reuse a verified cache offline or fetch
the listing and archive over HTTPS. It checks the listing against the pin and every file
against the listing before replacing the cached tools. See [plugin tests](plugin/TESTING.md).
For a manual install, [verify and extract a published archive](#tasks-and-test-buttons)
and set `AL_BIN_DIR` to the folder containing both programs. On Linux and macOS, you can
also [build from source](#ahead-of-a-release-linux-and-macos).

To try it without installing:

```bash
claude --plugin-dir /path/to/al.language.zed/plugin
```

### What it adds

An MCP server, wired to the project the session opened, exposing the tools listed
under [MCP Automation](#mcp-automation). Eight skills, which Claude Code loads by
itself when a question matches one:

| Skill | Answers |
| --- | --- |
| `bc-symbol-lookup` | Where an object, table, field, codeunit or enum is defined, which app defines object N, what fields a table has, what an enum accepts |
| `bc-base-app-source` | The source of a procedure or trigger, including code that only exists inside a `.app` package |
| `bc-event-map` | Who subscribes to an event, who publishes it, its parameters, which integration event to subscribe to |
| `bc-impact-check` | Who calls or uses a symbol, what a change to a field or a signature breaks |
| `bc-object-id-allocator` | The next free object ID inside `app.json`'s `idRanges`, and the next free field number |
| `bc-test-locally` | Running AL tests on the built-in interpreter, coverage, which tests a change affects, which tests need a live tenant |
| `bc-upgrade-impact` | What a dependency version bump breaks: removed symbols, changed signatures, subscribers pointing at events that no longer exist |
| `bc-workspace-health` | Pre-build and pre-deploy audit: duplicate or out-of-range IDs, SQL anti-patterns, dead code, missing annotations, permission coverage |

Two subagents. `bc-symbol-scout` runs the lookups on a cheap model and returns
the answer instead of the payload, because several of these calls return
hundreds of kilobytes. `bc-cop-fixer` drives lint diagnostics to
zero on a named set of files.

Two hooks. `SessionStart` emits a short routing note when the working
directory holds an AL `app.json`, and nothing anywhere else. In that
directory it also prints how to install `al-lsp` and `al-explorer` when neither
is available and the plugin has no verified digest for the release. `SessionEnd` runs `al-explorer daemon-shutdown` in
the same kind of directory, so the daemon and its dependency source index do
not outlive the session.

### Notes

The skills are written for what the tools return today. Each one names the
compact call: `--limit`, `--offset` and `--fields` on every list, `--scope` on
the package-wide reports, `source --list-procedures` for signatures without
bodies, and `--compact` for one-line JSON. `plugin/ROADMAP.md` records the
workarounds the skills used to carry and the change that removed each one, and
`plugin/TESTING.md` records the agent runs behind the current wording.

Validate a change with `make plugin-validate`.

## Native AL Test Runtime

The local runner interprets a supported subset of AL test bodies directly from tree-sitter trees, without a .NET runtime or live Business Central server. It enforces a pure-logic mode and a workspace-record mode, and routes tests that need platform semantics to live BC. It handles:

- A defined subset of statement execution for blocks, `if`, `while`, `for`, `foreach`, `repeat`, `case`, assignment, expression statements, `exit`, and `asserterror`.
- A defined subset of expression evaluation for literals, identifiers, unary and binary operators, arithmetic, comparisons, boolean logic, string concatenation, and parenthesized expressions.
- A listed set of built-ins (`Error`, `Message`, `StrSubstNo`, `Format`, string, math and date functions including `CalcDate` and `Evaluate`), `Text`, `List`, `Dictionary` and enum methods, arrays, and the `Library Assert`, `Library - Variable Storage`, `Library Random` and `Any` test libraries. [Native test runtime](Docs/features/native-test-runtime.md) has the full list.
- Static, BC-free test discovery. Codeunits are discovered by `Subtype = Test` or contained `[Test]` procedures, but only `[Test]` methods are returned as executable tests. Lifecycle methods are not listed as tests.
- JUnit XML (validates against the Jenkins xunit plugin `junit-10.xsd`, fixture in `crates/al-test/tests/fixtures`), default static-call-graph Cobertura, and opt-in dynamic executed-line/decision coverage from interpreter runs.
- Interpreter-backed mutation testing over both local tiers, including stable parallel mutant execution. Mutants without interpreter-runnable coverage are reported as survived.

The conservative router classifies resolved syntax bodies across the transitive workspace call/event
graph, including test initialize/cleanup procedures, configured handlers, and codeunit-wide shared
state. `Interp` and supported `InterpRecord` codeunits run locally from `test-run`, `test-run-all`,
the TUI, and MCP `al_runtests`. Codeunits that need base-app/package tables, unsupported record
behavior, HTTP, UI, reports, sessions, or transactions route to `liveBc` and run only with live execution enabled.

The record runtime reads workspace table definitions and provides isolated in-memory data, keys, BC-style filters, common CRUD/navigation methods, and CalcFormula-backed FlowFields. It does not emulate platform triggers, transactions, permissions, RecordRef/FieldRef, or package-only table schemas.

`test-run-all --filter` applies a case-insensitive method glob, where `*` matches any run of
characters, before backend routing, including when the initial request targets a whole codeunit.

`test-snapshot capture` runs one exact test method on live Business Central and writes breakpoint
samples to a snapshot file. Both capture and replay execute server code and require a matching tenant. `validate` and `diff` work offline: `validate`
checks an existing file and `diff` compares two files.

## Specialized AL Workflows

The native engine supports workflows that a generic editor action does not cover.

- Impact analysis: ask what consumes `Customer`, `Customer."Credit Limit"`, `Sales-Post.PostDocument`, or another object/member symbol.
- Table impact: see record variables, record parameters, source tables, data items, table relations, FlowField formulas, `Database::` references and extensions, grouped by object. Uses inside a procedure body need the source, which a package holds when its publisher ships it.
- Event source resolution: resolve the publisher behind an `EventSubscriber`.
- Subscriber discovery: find subscribers for an integration/business event.
- Event tracing: follow publisher to subscriber chains, including multi-hop propagation trees.
- Integration event suggestion: start from an object, procedure, table, or event and get candidate integration events to subscribe to, with `[EventSubscriber]` examples to paste and the path that leads to each event.
- Entrypoint discovery: identify procedures with no incoming calls from the workspace-enriched graph.
- Dead-code detection: report unused procedures, unreferenced fields, and orphaned subscribers with confidence levels.
- SQL scan: find patterns such as `FindFirst` in loops, `Get` in loops, `CalcFields` in loops, and unfiltered `FindSet`.
- Architecture lint: validate project-specific dependency rules from `.alarch.json`.
- Duplicate detection: find repeated AL code blocks.
- Breaking-change and upgrade analysis: compare public surfaces, obsolete metadata, permissions,
  and upgrade risk against a previous `.app` supplied with `--baseline-app`. Without a baseline the
  commands report that the analysis was not evaluated.
- Dependency upgrades: `package-diff <old.app> <new.app>` lists the changes between two versions
  of a dependency that this workspace's code uses (`--all` lists every change), and
  `obsolete --used` lists the workspace's calls to obsolete procedures.
- ID allocation: `free-ids` returns the next free object ID, table field number or enum ordinal
  inside the `app.json` `idRanges`, counting workspace and dependency objects in the same range.
- Permission and data audits: inspect permission sets, table data classification, and missing metadata.
- XLIFF tooling: generate, refresh, inspect untranslated entries, and suggest translations from workspace symbols.
- Bulk fixes: add application areas, tooltips, data classification, organize files, and sort members.

The shared daemon catalog is available from the CLI and from MCP, where `al_call` reaches every
dispatcher method. Contributor tasks call the same CLI, and editor actions use the same lower-level
implementations. XLIFF refresh/untranslated/suggest and code actions are callable through
`al_call` without a named alias. Low-level `.app` inspection is a Rust library API and has no
daemon or MCP method.

## Command And Feature Surface

### Zed Integration

The extension manifest registers:

- The `AL` language package.
- The `al-lsp` language server.
- The `al-tools` MCP context server.
- The `al` debug adapter and debug locator.
- AL and JSON snippets.
- Business Central themes.
- The AL tree-sitter grammar revision used by Zed.

The Zed extension resolves `al-lsp` in this order:

1. The managed copy `dev/al-lsp` in the extension's work directory. On Linux
   that is `$XDG_DATA_HOME/zed/extensions/work/al`, default
   `~/.local/share/zed/extensions/work/al`. On macOS it is
   `~/Library/Application Support/Zed/extensions/work/al`. `make install`
   follows `XDG_DATA_HOME`. `ZED_WORK_DIR` overrides the directory. It builds with the optimised `editor` cargo profile (`target/editor`) and
   writes `dev/al-lsp` together with `dev/al-explorer`, `dev/bridge` and `dev/BUILD`, which
   holds the `al-lsp --version` line of the copy.
2. The GitHub release tagged with the extension's own version (`v` plus the
   version in `extension.toml`). At the first launch in a session the extension
   checks the downloaded files against the saved `binary-checksums.txt` for
   this platform. A complete copy works offline. If a file is missing or
   damaged, the extension downloads and verifies a replacement before moving
   it into place. It removes old versions after a successful check.

`al-lsp` on `PATH` is not consulted. Every launch the extension builds (language
server, debug adapter, AL Tools) passes `--extension-build <version>+git.<commit>`.
`al-lsp` compares that with its own build: the version and the commit, or the version
only for a release download, which is built from the tag. On a mismatch it logs one line at
start and shows one warning after `initialize`: which `al-lsp` build runs, from which path,
and which extension build it does not match. No flag, or a matching build, is silent.

`lsp.al-lsp.binary.path`, `lsp.al-lsp.binary.arguments` and the debug adapter path
are not in that list. Zed hands the extension one value with a worktree's
`.zed/settings.json` merged into the user's own, and those keys name a program
and its command line, so a clone could choose what runs on open. `make install`
and its `dev/` copy is how you point at a specific build. See
[current limitations](Docs/current-limitations.md#zed-worktree-settings-and-executable-paths).

### LSP Features

The native language server covers diagnostics, hover, completion, definition, references, document symbols, workspace symbols, formatting, range formatting, folding, rename, semantic tokens, CodeLens, inlay hints, signature help, code actions, and pull diagnostics.

LSP execute commands include:

- `al.downloadSymbols`
- `al.downloadSymbolsServer`
- `al.downloadSymbolsNuget`
- `al.clearSymbolCache`
- `al.formatFile`
- `al.lintFile`
- `al.getStatus`
- `al.doctor`
- `al.reindex`
- `al.compile`
- `al.applyRecommendedSettings`

Code actions include quick fixes plus source actions such as add doc comment, wrap in region, add using, convert `if` to `case`, eliminate `with`, make method local, implement interface stubs, add parentheses to bare calls, convert event subscriber literals, move `ToolTip` to table field, convert promoted actions to `actionRef`, set `ApplicationArea`, and fix report layout.

CodeLens emits lenses with three more execute commands, which the same dispatcher handles:

- `al.findReferences`
- `al.showProfiler`
- `al.runTest`

### Commands that need no `PATH` install

The installed language package ships the tasks in `languages/al/tasks.json` plus the inline
runnables in `languages/al/runnables.scm`. Every one of them runs `command = "al-explorer"`, so they
need the directory containing the installed tools on `PATH`. Stable Zed task definitions cannot
address a binary the extension downloaded into its own work directory. Follow
[Tasks and test buttons](#tasks-and-test-buttons) to install the matching CLI.
Run the **AL: Doctor** code action in an AL file to see the server version and path.
To [check the task CLI version](Docs/features/language-assets.md#check-the-task-cli-version),
run `al-explorer version` in Zed's task picker.

Two surfaces cover the same operations with no `PATH` install, because both run the `al-lsp` process
the extension resolves for itself: LSP execute commands cover compilation, formatting, linting,
cache management, and test CodeLens actions, and the registered **AL Tools** MCP server exposes named
tools such as `al_build`, `al_symbolsearch`, and `al_deadcode`. Its generic `al_call` tool reaches the
complete shared daemon command catalog.

### `al-explorer` CLI/TUI

`al-explorer` is the terminal client for `al-lsp`. In command mode it is a JSON-RPC client for the daemon and supports `--json` for scripts and CI. With no subcommand, it opens a TUI with object browsing, event chains, call graphs, profiler views, and test runner views on Linux, macOS, and Windows.

The CLI command surface includes:

- Project/setup: `setup`, `doctor`, `diag`, `new`, `packages`, `deps`, `deps-graph`, `clear-cache`, `daemon-shutdown`, `init-debug`, `trust`.
- Build/toolchain: `compile`, `pack-native`, `package`, [`pack-compiled` (inspectable generated AL)](Docs/reference/cli-commands.md#compiled-apps-with-generated-al), `publish`, `download-symbols`, `authenticate`.
- LSP-style queries: `hover`, `definition`, `references`, `signature`, `completions`, `symbols`, `folding`, `tokens`, `parse`, `rename`, `hints`.
- Symbols and objects: `search`, `object`, `by-id`, `source`, `location`, `composed`, `builtins`, `rules`, `error-codes`, `generate-completions`, `version`.
- Events and insight: [`field-journey` (offline field reads and writes)](Docs/reference/cli-commands.md#field-journey), `events`, `subscribers`, `event-source`, `trace`, `intercept`, `entrypoints`, `graph`, `impact`, `suggest-event`, `insight-stats`.
- Analysis: `metrics`, `dead-code`, `sql-scan`, `duplicates`, `arch-lint`, `native-check`, `free-ids`, `breaking`, `upgrade`, `obsolete`, `package-diff`, `audit-data`, `permission-audit`, `profiler-hints`.
- Formatting/refactoring/codegen: `format`, `lint`, `fix`, `permissions`, `generate`, `add-application-area`, `add-tooltips`, `add-data-classification`, `sort-members`, `organize-files`.
- Debug/profiling: `debug`, `snapshot`, `profile`.
- Tests: `tests`, `test-run`, `test-run-all`, `test-coverage`, `test-mutate`, `test-affected`, `test-classify`, `test-snapshot`, `test-results`.
- Translation: `xlf`.

Nested command groups include `debug start|breakpoint|state|eval|continue|step|history|stop`, `snapshot start|status|finish|list|show`, `profile start|status|stop|analyze`, `test-snapshot validate|diff` (`capture` and `replay` are not available yet), and `xlf generate|refresh|untranslated|suggest`. `daemon-shutdown` stops an existing daemon for the current project without starting one, so a cold-start check can begin with no daemon running.

### Daemon Protocol

`al-lsp daemon` is the shared backend used by the CLI and contributor `.zed` tasks. The MCP bridge
calls the same dispatcher in-process. Native `al-lsp --stdio` LSP mode uses LSP handlers over the
same workspace/query/build modules rather than the daemon dispatcher. `al-lsp --dap` is a separate
stdio DAP mode with its own debug session plumbing.

## Symbol And Package Architecture

The symbol engine reads and indexes `.app` packages natively:

- `.app` files are read natively as NAVX/ZIP packages.
- `NavxManifest.xml` and `SymbolReference.json` are parsed directly.
- The `al-symbols::app_inspect` library API can list, classify, and safely extract package entries
  for format and provenance audits. `al-explorer` and MCP do not expose it.
- Source files embedded in `.app` packages can be exposed as virtual source for navigation. Source indexes are warmed during package loading, and user-facing results distinguish workspace source, embedded source, generated public-API outlines, and identity-only metadata without scanning archives on ordinary request paths.
- Archive entries, manifest size, symbol size, and total package size are bounded.
- Parsed package data is cached on disk and validated before reuse.
- Package indexing is parallelized and loaded into shared in-memory indexes.
- Composed object views combine base objects and extensions for table/page-style workflows.
- NuGet package IDs are resolved from AL dependencies, including country-specific symbol packages where applicable.
- Symbol downloads are deduplicated, concurrent, bounded, and loaded without daemon restart.

So symbol search, completions, object lookup, event discovery, and impact analysis run as ordinary editor and CLI queries, without invoking the compiler or crawling packages each time.

## Build, Package, And Debug Pipeline

`al-lsp` and `al-explorer` keep the Microsoft AL compiler as an option and handle the steps around a build natively:

- Toolchain discovery finds ALTool, `.NET`, compiler paths, bridge files, and project manifests.
- The daemon `compile` dispatcher, LSP `al.compile`, publish path, and DAP launch compile with
  Rust-managed `dotnet alc` when the toolchain is found, and with the verified native emitter
  (structured native diagnostics) when it is not.
- `al.useOfficialCompiler=true` requires `alc` on every shared compile/package surface and
  `false` forces the native emitter.
- Compiler output from the Microsoft path is normalized into structured diagnostics.
- The package cache path is selected explicitly.
- Analyzer lists can be passed through command surfaces.
- The Rust-managed `dotnet alc` fallback uses deterministic temp output and final handoff when possible.
- Builds use `alc` when the toolchain is found. Native `.app` emission is the fallback, or the build path when `al.useOfficialCompiler` is `false`. Publishing to live Business Central remains the final compatibility check.
- Launch/debug workflows compile on launch, locate the correct `.app`, publish/deploy where needed, and connect Zed to the BC debug backend through the native adapter.

Zed users get launch and attach workflows from the extension itself, without a copy of the VS Code extension.

## Generated Files And Repository Invariants

Several directories are generated or synchronized output. A manual edit in the wrong place is overwritten by the next generation run, or puts Zed out of step with the native parser.

- `tree-sitter-al/generator/tools/al-gen/src/main.rs` is the main generator.
- `tree-sitter-al/generator/tools/al-gen/src/zed_language.rs` and `tree-sitter-al/generator/tools/al-gen/templates/zed-language/` own the generated Zed language package.
- `tree-sitter-al/grammar.js`, `tree-sitter-al/src/parser.c`, `tree-sitter-al/src/scanner.c`, `tree-sitter-al/src/keywords.c`, and `tree-sitter-al/src/node-types.json` are generated grammar/parser artifacts.
- `tree-sitter-al/queries/` holds the seven shared query files. The generator writes `highlights.scm`, `folds.scm`, `locals.scm` and `textobjects.scm`. `brackets.scm`, `indents.scm` and `outline.scm` are written by hand there.
- `tree-sitter-al/data/*.json` contains committed language metadata consumed by `al-syntax`. Some files are generated by `al-gen`, some by `al-extract`, and some are static curated data.
- `languages/al/` is tracked generated output. Do not edit it by hand. The seven query files are copied from `tree-sitter-al/queries`. `config.toml`, `injections.scm`, `inline_values.scm`, `overrides.scm`, `runnables.scm`, `semantic_token_rules.json` and `tasks.json` are copied from templates in `tree-sitter-al/generator/tools/al-gen/templates/zed-language/`.
- `themes/bc-themes.json` is generated from Business Central VS Code theme data.

Release-critical invariants:

- `extension.toml` `[grammars.al].rev` must match the submodule commit recorded in the superproject gitlink for the release commit. A leading `+` in `git submodule status` is a release blocker.
- Product versions for `zed-al`, `extension.toml`, `al-lsp`, `al-explorer`, and their lockfile entries move
  together. Library crates keep independent semantic versions.
- `zed_extension_api` must stay pinned to a released crates.io API in committed release state.
- Release asset names in `src/lib.rs` must stay aligned with `.github/workflows/release.yml`.
- `languages/al` must be current against `al-gen --zed-language-only`. CI and release hygiene fail when those generated files drift.
- Dirty submodule changes must be committed inside `tree-sitter-al` and then the superproject pointer must be updated before tagging a reproducible release.

## Installation

Install **AL Language (Business Central)** (ID `al`) from a clone with
[Zed's Install Dev Extension command](https://zed.dev/docs/extensions/developing-extensions#developing-an-extension-locally).
This project [isn't listed in the gallery](https://github.com/Brad-Fullwood/al.language.zed/issues/40).
The gallery entry [AL (Business Central)](https://zed.dev/extensions/al-business-central)
(`al-business-central`) is a separate extension by Malthe Hensberg.
If you already use that extension, the [debugger-only companion](extensions/al-debugger/README.md)
adds debugging without starting another language server. The full extension already includes debugging.

Zed builds the extension locally. Install Git and [Rust with rustup](https://rustup.rs/).
On Windows, include the Visual Studio C++ Build Tools that rustup offers.
For a released version, skip `make install` on all platforms.

### A released version

Choose a tag from [GitHub Releases](https://github.com/Brad-Fullwood/al.language.zed/releases)
that has your platform archive, `checksums.txt` and `binary-checksums.txt`. Use the same tag
for the extension and the command-line tools. If the v0.6.0 files aren't available yet,
replace `v0.6.0` in the command below with the published tag, including the `v`.

1. Run `git clone --recurse-submodules --branch v0.6.0 https://github.com/Brad-Fullwood/al.language.zed`.
2. If you used `make install` before, quit Zed and move the `dev` folder out of the
   extension's work directory. On Linux the default is `~/.local/share/zed/extensions/work/al/dev`.
   On macOS it is `~/Library/Application Support/Zed/extensions/work/al/dev`.
   Keep the folder as a backup. A copy in `dev` takes priority over the download.
3. In Zed's command palette, run `zed: install dev extension`. Select the `al.language.zed`
   folder containing `extension.toml`. Zed can download the `wasm32-wasip2` target and
   WASI SDK as it builds the extension. Keep the clone in place.
4. Open your AL project folder (the one containing `app.json`) and an `.al` file.
   If you trust the project, choose **Trust and Continue** when prompted. Zed reuses
   a verified copy of the matching tools or downloads them and checks the files
   against `binary-checksums.txt`.
5. In the `.al` file, choose **AL: Doctor** from the code actions. The **Language server**
   line shows the version and path of `al-lsp`. If the action is missing, check
   [project trust](#first-open-of-a-project) and run `zed: open log` to see any errors.

You can edit AL files even if the report says `al-explorer` is missing. The **AL: Doctor**
task, like other AL tasks, needs the command-line tools.

### Tasks and test buttons

Zed's tasks and the run buttons beside tests look for `al-explorer` on `PATH`.
They can't use the copy that Zed downloads for the extension.

1. Find the [GitHub release](https://github.com/Brad-Fullwood/al.language.zed/releases) that matches
   the server version in **AL: Doctor**. Save `checksums.txt` and the archive for your system
   in an empty folder.
2. Run the matching check in that folder. On Linux and macOS, look for the archive name
   followed by `OK`. On Windows, compare the full hash with the entry for that ZIP in
   `checksums.txt`, ignoring letter case. Stop if the check fails or the entry is missing.

   | System | Archive | Check |
   | --- | --- | --- |
   | Linux x64 | `al-linux-x86_64.tar.gz` | `sha256sum -c --ignore-missing checksums.txt` |
   | Linux ARM64 | `al-linux-aarch64.tar.gz` | `sha256sum -c --ignore-missing checksums.txt` |
   | macOS Intel | `al-macos-x86_64.tar.gz` | `grep -F al-macos-x86_64.tar.gz checksums.txt \| shasum -a 256 -c` |
   | macOS Apple silicon | `al-macos-aarch64.tar.gz` | `grep -F al-macos-aarch64.tar.gz checksums.txt \| shasum -a 256 -c` |
   | Windows x64 (PowerShell) | `al-windows-x86_64.zip` | `(Get-FileHash al-windows-x86_64.zip -Algorithm SHA256).Hash` |

   You can also check the archive's origin with GitHub CLI. For Linux x64, run
   `gh attestation verify al-linux-x86_64.tar.gz --repo Brad-Fullwood/al.language.zed`.
   For other systems, substitute the archive name from the table.

3. Extract the whole archive into a new folder. Keep `al-explorer`, `al-lsp` and `bridge/`
   together. The CLI starts its own copy of the server.
4. Add the folder containing the two programs to your user `PATH` and restart Zed.
   If `al-explorer` is missing, the **AL: Doctor** code action suggests a folder and
   shows how to set `PATH` on your system.
5. In Zed, run `task: spawn`, type `al-explorer version` and press `Alt+Enter`
   (`Option+Enter` on macOS) to [run the command](https://zed.dev/docs/tasks#oneshot-tasks).
   It should print `al` followed by the version shown by the **AL: Doctor** code action.
   If you see a different version, move the extracted folder ahead of older copies on
   `PATH` and restart Zed.

### Ahead of a release (Linux and macOS)

The default branch can carry a version that has no release yet. The extension then finds no
`al-lsp` to download, and `make install` builds both programs from the clone. It needs the
`wasm32-wasip2` target (`rustup target add wasm32-wasip2`), the .NET 8 SDK, GNU `make` and a C
compiler and linker (gcc or clang on Linux, the Xcode Command Line Tools on macOS).

1. Run `git clone --recurse-submodules https://github.com/Brad-Fullwood/al.language.zed`.
2. In Zed, run `zed: install dev extension` from the command palette and choose the clone's directory.
3. In the clone, run `make install`, then restart the AL language server in Zed (`editor: restart language server`) if an AL project is already open. `make install` copies `al-lsp` and `al-explorer` to `~/.local/bin` and into `dev/` in the extension's work directory.

After a pull, click **Rebuild** on the AL extension in Zed's Extensions panel (or run `zed: install dev extension` first) and then run `make install`. Uninstalling the extension in Zed removes its work directory (`extensions/work/al/`), including `dev/al-lsp`; if you uninstall and reinstall the dev extension, run `make install` (or `make install-files` if already built) afterward.

### First open of a project

1. Zed opens a project it has not seen before in Restricted Mode, with the dialog "Unrecognized
   Project" and the buttons "Stay in Restricted Mode" and "Trust and Continue". Zed starts no
   language server in Restricted Mode, so `al-lsp` starts after you click "Trust and Continue".
   This is Zed's own trust. The project's AL settings that can load code, run programs or receive
   credentials stay off until you also run `al-explorer trust` (see
   [Settings that need project trust](#settings-that-need-project-trust)).
2. "AL toolchain not found: ALTool is not installed. Install it with: dotnet tool install --global
   Microsoft.Dynamics.BusinessCentral.Development.Tools" means `al-lsp` found no Microsoft AL
   compiler (`alc`). The editor keeps working, and builds use the native emitter in place of `alc`.
   To build with `alc`, run that command and restart the language server.
3. If the package folder (`.alpackages` unless `al.packageCachePath` names another) lacks
   a required version, Zed asks whether to download the missing symbols. In v0.5.4, answer
   the prompt to start project diagnostics. In v0.6.0, diagnostics start before you answer
   and the prompt shows the first missing dependency's name and version from `app.json`.
   "From NuGet" downloads the packages there from the NuGet feeds. "From Server" appears when the project has a launch configuration and downloads
   them from that Business Central environment. Until the packages are there, references to them
   stay unresolved. "AL: Download Symbols (NuGet)" and "AL: Download Symbols (Server)" do the same
   later.
4. If Zed reports that `al-explorer` is missing, follow [Tasks and test buttons](#tasks-and-test-buttons).
   The **AL: Doctor** code action repeats the check at any time.

### Release files

Zed uses the [platform archives](#tasks-and-test-buttons) for automatic downloads.
There is no 32-bit x86 build. The release also includes `extension.wasm` and `extension.toml`.
Those two files alone lack the grammar, `languages/al`, `snippets/*.json` and
`themes/bc-themes.json` that Zed packages when you install the clone.

Every native archive includes `al-lsp`, `al-explorer`, and the semantic bridge files (`.exe` binaries on Windows). Daemon IPC uses Unix-domain sockets on Linux/macOS and named pipes on Windows.

For manual downloads, `checksums.txt` lists the SHA-256 of each platform archive,
`extension.wasm`, `extension.toml` and `binary-checksums.txt`. For automatic downloads,
the extension checks each extracted file against its `<archive>/<path>` entry in
`binary-checksums.txt`. It rejects missing, extra or changed files before making the
programs executable. See [Current limitations](./Docs/current-limitations.md#releases)
for why the extension can't check the archive itself.

The language server, debugger and **AL Tools** MCP server use the copy of `al-lsp` that
Zed resolves. The [language tasks and run buttons](Docs/features/language-assets.md#al-explorer-must-be-on-path)
and the contributor tasks in `.zed/tasks.json` use `al-explorer` on `PATH`.

## Zed Settings

To run a build of your own, run `make install` in the extension repository. It
builds `al-lsp` and `al-explorer` with the `editor` cargo profile (optimised, no LTO)
and copies them to `dev/` in the extension's work directory. The extension ignores
`lsp.al-lsp.binary.path` and `lsp.al-lsp.binary.arguments`.

Common AL settings:

```json
{
  "lsp": {
    "al-lsp": {
      "settings": {
        "al.enableCodeAnalysis": true,
        "al.diagnosticsScope": "project",
        "al.useOfficialLsp": false
      }
    }
  }
}
```

`al.useOfficialLsp` replaces `al-lsp` with altool's `launchlspserver` (altool v17 or later). It is not the server VS Code runs. It gives hover, go to definition, references, rename, formatting and completion, and no diagnostics, code actions, code lens or inlay hints. By default the extension runs
this project's native `al-lsp`. The extension reads `al.useOfficialLsp` and `al.useOfficialDap` from `lsp.al-lsp.settings` only, and when one is set in several shapes the flat key wins (see [Settings Reference](Docs/reference/settings.md)). Set `AL_DOTNET_PATH` to select a specific executable
for Microsoft .NET-hosted AL tools. Otherwise the toolchain resolves `dotnet` from `PATH`.

The [settings reference](Docs/reference/settings.md) lists each setting with its type, default, and
description, and [examples/zed-settings.jsonc](examples/zed-settings.jsonc) is a template to copy. `al.enableNativeLint` and
`al.nativeLintRules` control the native file, project-semantic, transaction, obsolete, and
architecture rules (`AL-NL*`/`AL-NC*`) and the name and member binding errors `AL0118` and `AL0132`, which need no .NET bridge. Type checking and undeclared procedure calls still need `alc` or the bridge. For example, set `"AL-NL005": false` to disable the
SetLoadFields rule. Microsoft's CodeAnalysis bridge is optional and adds to the native diagnostics.

In v0.6.0 no `lsp.al-lsp.settings` key autocompletes or validates as you type. The extension builds against Zed extension API 0.7.0 (`Cargo.toml`), so its settings-schema methods are compiled out. They sit behind the `zed_api_0_8` cfg in `src/lib.rs`, which `build.rs` sets only when `Cargo.lock` resolves the API to 0.8.0 or later. The settings still apply. Copy keys from the template above.

### Settings that need project trust

Settings a repository carries in its own `.vscode/settings.json`, `.zed/settings.json` or
`.vscode/launch.json` apply on a clone, which makes a few of them a way to choose what runs on
your machine: analyzer assemblies, raw `alc` switches, assembly probing paths, package feeds, and
the Business Central server a cached token is sent to. Those apply only after
`al-explorer trust`. Everything else applies without trust. See
[project trust](Docs/features/project-trust.md) for the full list, the message you get when
something is ignored, and how agents are treated.

### Project-file schemas (app.json, rulesets)

This extension ships JSON Schemas for the AL project files you edit by hand: `app.json`,
`*.ruleset.json`, `.alarch.json`, `AppSourceCop.json`, and `migration.json`. Associate them with
Zed's bundled JSON language server using the `json.schemas` block in
[examples/zed-settings.jsonc](examples/zed-settings.jsonc). The mapping is documented in the
[settings reference](Docs/reference/settings.md#project-file-schemas).

## Debugging

The extension registers the `al` debug adapter and debug locator. Snippets cover common Business
Central launch and attach configurations, including browser launch, tenant/environment settings,
sandbox attach, and agent-session fields. Debug-config schemas are tracked for reference.
Configurations are authored through the bundled snippets. See [Zed Settings](#zed-settings) and the
[settings reference](Docs/reference/settings.md) for language-server and project-file schemas.

Debug support has three layers:

- Native Zed/DAP integration in `al-lsp --dap`.
- Stateful MCP debug control through the `al_debug` tool in `al-lsp mcp`.
- Business Central runtime/debug service integration for actual AL execution.

The native adapter implements launch/attach, publish, breakpoint, stepping, stack, scopes, variables, and evaluate flow against BC REST/SignalR. MCP clients can attach, set conditional breakpoints, inspect state, stack, locals, globals, and expanded values, evaluate expressions in a selected frame, continue, step, inspect history, and stop. The MCP process retains the native session between tool calls. It exposes structured debug operations rather than raw DAP frames. AL itself executes on the BC runtime. See [the DAP feature guide](Docs/features/debugging-dap.md#mcp-debug-control).

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md) for generated-file ownership, the verification matrix, and
the required grammar-first publishing workflow.

Prerequisites:

- Rust stable, with a C compiler and linker (gcc or clang on Linux, the Xcode Command Line Tools on
  macOS, the Visual Studio C++ Build Tools on Windows).
- `git` and GNU `make`.
- `wasm32-wasip2` target (Zed loads the Rust extension as a WebAssembly
  component. A Preview 1 core module is invalid).
- .NET SDK 8.0.
- `git submodule update --init --recursive`.

Additional prerequisites for `make grammar`:

- `tree-sitter` CLI.
- An installed Microsoft AL extension containing `syntaxes/alsyntax.tmlanguage` in VS Code or Cursor extension directories.
- Microsoft CodeAnalysis DLL inputs when regenerating extracted built-in/runtime metadata through `al-extract`.

Common commands:

```bash
make build
make install       # optimised al-lsp and al-explorer for Zed (cargo profile `editor`)
make install-lsp   # rebuild and copy al-lsp and al-explorer
make grammar
make language
scripts/check-repo-consistency.sh
scripts/check-release-hygiene.sh
```

`make grammar` regenerates tree-sitter artifacts from the generator and then runs `tree-sitter generate`. Treat the generated diff as part of the language package, not as hand-authored grammar code.
`make language` regenerates only `languages/al` from generator-owned query outputs and templates. It does not require the Microsoft AL extension or the tree-sitter CLI, so it is the fast path after changing Zed language config/query templates.
`scripts/check-repo-consistency.sh` checks repository slug drift only. `scripts/check-release-hygiene.sh` is the broader release gate for version alignment, tag/version alignment, submodule/rev alignment, required generated artifacts, generated-source/generated-output co-change, and optional exact-commit CI success.

Useful validation:

```bash
cargo fmt --all --check
cargo test --workspace --exclude zed-al
cargo test -p zed-al
cargo test -p al-protocol
make wasm
cargo test -p al-test-harness
scripts/check-repo-consistency.sh
scripts/check-release-hygiene.sh
make language
```

Daemon IPC is tested against the host's real transport: Unix-domain sockets on Linux/macOS and
named pipes on Windows. CI's native `windows-latest` job builds `al-lsp` and `al-explorer`, runs the
protocol tests, and runs `cli_smoke` plus `extension_smoke` end to end, because a cross-compile
alone does not run the named-pipe code. See the [testing guide](Docs/testing-guide.md#daemon-ipc-on-linux-macos-and-windows).

The semantic bridge is behind the `semantic` cargo feature. Release binaries build `al-lsp` with `--features semantic` so the in-process .NET bridge and `AlBridge.dll` are included.

## Release Process

Releases are tag-driven. Pushing a `v*` tag starts `.github/workflows/release.yml`, which first runs the release hygiene preflight, then builds native binaries for Linux, macOS, and Windows, builds the Zed WASM extension, generates checksums, and creates the GitHub release. The preflight blocks artifact creation unless the tag/version/submodule/generated-file invariants pass, a CI push run on `dev` or `main` has succeeded on the tagged commit, and that commit is on `dev` or `main`.

Before tagging:

1. Start from a clean worktree except for the intentional release changes.
2. Commit and push any `tree-sitter-al` changes inside the submodule.
3. Merge the grammar commit into the grammar repository's `dev` with a fast-forward or a merge commit.
   The release preflight fails when the pinned commit is not on that branch.
4. Update the superproject gitlink and `extension.toml` revision to that commit.
5. Regenerate `languages/al` and confirm `git submodule status` has no leading `+`.
6. Bump the synchronized product versions in `extension.toml`, root `Cargo.toml`, `al-lsp`,
   `al-explorer`, and `Cargo.lock`. Version library crates independently when their APIs change.
   The release hygiene check also requires the new tag in the Windows `--branch` clone of README
   Installation and of the release notes, and in `AL_RELEASE_TAG` of `plugin/scripts/al-bin.sh`
   and `plugin/scripts/al-fetch-release.sh`.
7. Make the tag name match the product version, for example `v0.3.0` for version `0.3.0`.
8. Write the release notes in `Docs/release-notes/<tag>.md`. The release publishes that file
   above the generated list of changes, and the preflight fails when it is missing or empty.
9. Run repository consistency checks, release hygiene checks, and the relevant test suite.
10. Require a green CI push run on `dev` or `main` for the commit being tagged, and that commit on
    `dev` or `main`. The tag workflow enforces both before building artifacts. Tag the commit
    on `dev` or `main` whose push run is green, not a commit of a feature branch.
11. Push the superproject commit only after the referenced grammar commit is available remotely.
12. Tag from the exact commit you want users to install.
13. Do not replace the assets of a published release. The extension keeps a download it
    already has, so a fix gets a new version and a new tag.

Every asset listed in `checksums.txt` also gets a Sigstore build-provenance attestation, signed
against the release workflow's own identity. Check a downloaded asset with:

```bash
gh attestation verify al-linux-x86_64.tar.gz --repo Brad-Fullwood/al.language.zed
```

The checksums that ship beside the archives show a download arrived intact. They are not a
signature, and the extension holds no key, so it does not verify one. See
[current limitations](Docs/current-limitations.md#releases) for what each check does and does not
cover.

## License

MIT, see [LICENSE](LICENSE).
