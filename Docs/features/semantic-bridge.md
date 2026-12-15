# Semantic Bridge (.NET CodeAnalysis)

**Module:** `crates/al-semantic/src/` + `crates/al-semantic/bridge/Bridge.cs`, `AlBridge.csproj`.
**Status:** ✅ shipped and integration-tested (feature-gated). **being retired** in favor of native Rust

The semantic bridge is the project's link to Microsoft's actual AL compiler semantics. When you want
*compiler-grade* diagnostics, type info, and completions (the things that need real name binding and
type checking), the bridge loads the .NET CLR **in-process** and calls Microsoft's `CodeAnalysis` API
through a JSON-over-FFI boundary. No subprocess, no socket: the bridge DLL and the Rust code share one
process and communicate via C-ABI function pointers.

## What it provides

| Bridge method | Used for | Rust caller |
| --- | --- | --- |
| `analyze(file, source, analyzers[], packageCache, [projectRoot], [openDocuments])` | compilation diagnostics + CodeCop/UICop/AppSourceCop/PerTenantCop | `server/diagnostics.rs` (phase 2) |
| `analyzeProject(projectRoot, analyzers[], packageCache, [openDocuments])` | compilation diagnostics + analyzer findings of every file in a project, as a build reports them | `server/diagnostics.rs` (project scope) |
| `typeAt(file, pos, [unsavedText], packageCache)` | hover fallback (semantic type at cursor) | `queries/hover.rs` |
| `completions(file, pos, [unsavedText], packageCache)` | member-access completion fallback | `queries/completions.rs` |
| `builtins()` | built-in types/methods catalog | LSP startup → `SemanticCache` |
| `errorCodes()` | error-code → severity/message catalog | the `errorCodes` RPC and `al-explorer error-codes` |
| `ping()` | health check | live contract test only |

## How it works

### Hosting & threading (`host.rs`, `bridge.rs`)

The .NET runtime starts once per process, because `hostfxr` refuses a second initialization. `host.rs`
keeps it in a static with the function loader and does not close it. A `DotNetHost` is one analysis
state in that runtime: `Init` loads the CodeAnalysis assemblies into an assembly load context of their
own and returns a handle, `HandleRequest` names the handle, and `Release` forgets the state when the
value is dropped. So a restart, a second workspace and another toolchain path each get a fresh state
without a new process. `FreeBuffer` frees a response. Every request is JSON in both
directions: `{ "method": ..., "params": ... }` → exactly one of `{ "result": ... }` or
`{ "error": ... }`. Rust validates lengths, UTF-8, JSON, and the response envelope before exposing a
result. CLR calls run via `tokio::task::spawn_blocking`. A process-wide semaphore and a host mutex
serialize them. The process-wide gate matters after a restart: an abandoned blocking task from an old
bridge generation cannot overlap the replacement generation.

### The C# side (`Bridge.cs`)

`Bridge.cs` is a thin **reflection** wrapper over `CodeAnalysis` types (SyntaxTree, SourceText,
Compilation, DiagnosticAnalyzer, NavTypeKind, ErrorCode, NavDiagnosticInfo). `Init` makes a
new state on each call and validates the minimum reflection surface before reporting success. `HandleRequest` validates and serializes one
request at a time. Handlers parse AL, build a compilation against the selected package cache, obtain
compiler diagnostics, run requested analyzer DLLs, and walk the semantic model for type and completion
information. Missing/incompatible APIs and requested analyzers are errors. They are not converted into
plausible empty results.

### Correctness contracts

- **Position:** LSP 0-based UTF-16 `(line, column)` is passed through unchanged. .NET string
  indexes are UTF-16 code units. The bridge validates that the line exists and that the column is on
  that line (including its end position). An invalid column cannot spill into a later line, and EOF is
  not shifted back to the previous character.
- **Unsaved text:** when `text` is supplied, the bridge uses the editor buffer instead of
  reading disk, so hover/completion reflect unsaved edits.
- **Project compilation:** `analyze` compiles a file inside the project folder the way `alc` does.
  The bridge passes `/project:<root>` and `/packagecachepath:<dir>` to Microsoft's own command-line
  parser, so `app.json` sets the compilation options, parse options and dependency references. Every
  `.al` file under the folder is part of the compilation, and the language server sends the text of
  the project's other open buffers in `openDocuments`, which replaces those files on disk. The
  compilation is kept per project (up to four) and updated one syntax tree at a time, so the dependency
  symbols load once: about 8 s on the first request for a Base Application project, then tens of
  milliseconds. Diagnostics are returned for the analyzed file only. Analyzers run through the per-file
  helper Microsoft's language server uses for its `File` analysis scope. A file outside the project
  folder, such as a rendered symbol file, is compiled alone. A project file over 16 MiB is left out
  of the compilation with a message on stderr, so it gets no diagnostics.
- **Disk changes:** a request that names a project carries `diskChanged`. When it is false the
  bridge keeps the `.al` file list of its last listing of the folder, does not check the size and
  time of files it read from disk before, and does not read `app.json` or list the package cache
  again. A file that was an open buffer and is closed now is read from disk. The client sets the
  flag after `note_disk_change`, on the first request of a bridge value (so after each restart),
  after a request that failed in the runtime, and on every request until `watch_disk_changes` has
  run. The language server calls `watch_disk_changes` once the client accepts its file watchers,
  and `note_disk_change` on each watched file event and each reload of the symbol packages. A request without the field lists the folder as before. The `stats` method returns `projectListings`, the number of folder listings, which the
  live test `live_bridge_disk` reads.
- **Project context:** hover and completion forward `al.packageCachePath`, or the discovered project's
  package directory, and the project root. Inside the project they use the same project compilation
  as diagnostics, so they see objects declared in other project files.
- **Resource limits:** 16 MiB per document, 32 MiB per JSON request, 256 MiB max response. Paths crossing
  the JSON/FFI boundary must be valid UTF-8 and fail explicitly otherwise.

### Resilience

- **Workspace lifecycle** (`al-workspace/src/semantic_lifecycle.rs`) performs lazy initialization,
  serializes restart attempts, caps repeated initialization failures, and emits one user
  notification for persistent failure, and a second one when the third attempt failed and the bridge
  stays off. `set_toolchain` selects the AL toolchain. When its CodeAnalysis path or version differs,
  the error codes and built-in types of the old one are dropped, the attempts count from zero, and
  the next request gets a bridge for the new one.
- **What a restart cures:** a poisoned host lock or a state that failed to start. When the runtime
  started but can not load `AlBridge.dll`, or a call does not return, only a new process helps and
  the message says to restart the language server.
- **Timeout and cooldown** (`al-semantic/src/bridge.rs`) apply a 30-second call timeout and prevent a
  retry stampede. `analyzeProject` has a 600-second limit instead. Generation checks prevent a late
  failure from tearing down a newer bridge.
- **One call at a time.** The bridge runs one call at a time, and a call waits for the one before it
  to finish before its own limit starts. Hover (`typeAt`) and member completion (`completions`) wait
  at most 2 seconds and then answer without the bridge. Every other call waits up to 660 seconds,
  longer than a project analysis, so a file's diagnostics wait out a running project pass.
- **Disk cache** (`al-semantic/src/cache.rs`, under `…/al-lsp/semantic/`) stores `builtins()` and
  `errorCodes()` keyed by
  sanitized toolchain version, turning a ~500 ms CLR call into a cache hit. Each atomic cache envelope
  also stores the exact unsanitized version, schema, and catalog kind, so sanitized-name collisions,
  stale formats, oversized files, partial writes, and corrupt JSON fail closed and regenerate.
- **Error-code catalog.** `errorCodes()` reads each `ErrorCode` value of the CodeAnalysis assembly
  through `DiagnosticDescriptor`: the localized message format, else the title, else
  "`<name>`. The compiler gives no description of this code.". The placeholder values 0 and below
  (`AL0000`, `AL-0001`, `AL-0002`) are left out. Each entry keeps its severity, and the list is sorted
  by code, so `--limit`/`--offset` pages are the same in every daemon. Cache schema 2 replaced the
  schema 1 files, whose messages were empty. `AL_ERROR_CODES_LIVE=1` makes a daemon read the
  catalog from the compiler and write the cache again.
- **One-shot user notification** when the bridge fails persistently (the LSP won't spam you).

## Feature gating

The bridge is behind the `semantic` Cargo feature. Release binaries are built with
`--features semantic`, bundling the in-process .NET bridge and `AlBridge.dll`. Without the feature,
`DotNetHost` is a no-op stub returning `NotInitialized`. The `al.enableCodeAnalysis` setting (default
true) further gates whether the bridge is initialized at all.

### Native host library

A build with `--features semantic` links `libnethost`, which finds the installed .NET runtime, from
one of two places. The default build does not use .NET and links neither.

- **Pinned package (default).** `crates/al-semantic/build.rs` builds `AlBridge.csproj` with
  `-p:AlNethostRid=<rid>`, so the restore downloads `Microsoft.NETCore.App.Host.<rid>` version 8.0.33
  (`AlNethostVersion` in the project, `NETHOST_VERSION` in build.rs) into the NuGet packages folder
  (`NUGET_PACKAGES`, or `.nuget/packages` in the home folder). build.rs records the NuGet content hash
  (SHA-512 of the package content) of that version for `linux-x64`, `linux-arm64`, `linux-musl-x64`,
  `linux-musl-arm64`, `osx-x64`, `osx-arm64`, `win-x64`, `win-arm64` and `win-x86`, and stops the
  build when `.nupkg.metadata` of the package carries another hash. Once the package is in the
  folder, the build works without network access.
- **Installed SDK.** `AL_NETHOST_DIR` names a folder that holds `libnethost.a` (`libnethost.lib` on
  Windows), usually the host pack of an installed SDK:
  `<dotnet root>/packs/Microsoft.NETCore.App.Host.<rid>/<version>/runtimes/<rid>/native`. build.rs
  then skips the download and the hash check and says so in a build warning.

When the library is missing, the build stops with the restore command and the `AL_NETHOST_DIR`
alternative. Cross builds (`AL_BRIDGE_PREBUILT`) run no restore: the host build of the bridge restores
the package of the target into a NuGet folder in the workspace, and the cross container gets that
folder through `NUGET_PACKAGES`.

## Microsoft comparison

The bridge executes Microsoft's `CodeAnalysis` engine and compiler/analyzer diagnostic APIs. It does
not reimplement their binding rules. It is not identical to the complete official AL Language Server:
diagnostics, hover and completion come from a project compilation configured by `alc`'s own parser,
while the official server owns more project/session configuration
and editor behavior. Claims of parity should
therefore be scoped to the CodeAnalysis operations actually exercised by the live contract test, not
the whole official extension.

## Native and Microsoft boundary

The bridge is optional Microsoft enrichment, not a prerequisite for the native
language server. Native workspace diagnostics, type/scope resolution, hover,
member completion, the generated builtin-function catalog, symbol/package
navigation, and verified `.app` emission all operate without a CLR. When a
native query has a sound result it wins. The bridge is consulted only for
additional Microsoft type/completion detail or exact CodeAnalysis diagnostics.

Native workspace diagnostics include `AL0118` (undeclared name) and `AL0132` (unknown Record
member) from a tree-based binding pass in `crates/al-emit`, using the codes and messages `alc`
prints. The pass reports only what declarations prove. Type checking, overload resolution and
undeclared procedure calls still need `alc` or the bridge.

Version-specific Microsoft error-code descriptions and the complete built-in
type/member catalog are cached from the installed toolchain. Without that
toolchain, diagnostics still carry their native code and message and generated
builtin functions remain available. The server does not invent Microsoft-only
catalog entries.

The same boundary applies to builds: the default verified native pipeline is
independent of this FFI bridge, while `al.useOfficialCompiler` deliberately
invokes the real `alc` subprocess when exact Microsoft compiler/analyzer
compatibility is required.

## How to use

You normally don't call the bridge directly. It powers diagnostics, hover, and completion
automatically. To control it:

- `al.enableCodeAnalysis` (default true): turn Microsoft bridge enrichment on/off.
- `al.backgroundCodeAnalysis`, `al.diagnosticsTrigger`, `al.diagnosticsScope`, `al.codeAnalyzers`,
  and `al.packageCachePath`: control scheduling, analyzer selection, and dependency lookup (see the
  [settings reference](../reference/settings.md)).

## Limitations

- No async inside a CLR call (sync mutex).
  The process has one .NET runtime, which unloads no assemblies, so the memory of a replaced
  toolchain's assemblies comes back when `al-lsp` ends.
  A timeout prevents *new* calls during cooldown but cannot interrupt an in-flight CLR call.
  A call that times out keeps running in the bridge and no restart is made. Semantic results come
  back when it ends, and `al.getStatus` reports `semanticBridgeBusySecs`. A call that does not
  return keeps the bridge off until `al-lsp` restarts, because the one call gate is shared by the
  whole process.
- The bridge has no compile method. `al.useOfficialCompiler` selects the `al-compile`
  subprocess backend, which does not route through this FFI bridge.
- Analyzer names resolve through `al_project::analyzers::discover_custom_analyzer` to an installed
  analyzer DLL or an explicit DLL path, and the project's own folders are searched only when the
  project is trusted. A file the project supplies, a copy found in those folders or the file a path
  into the project names, loads only when the trust record lists that file with the hash it has now,
  also when a link in the project leads outside it. Custom analyzer DLLs run in-process and must
  be treated as trusted code, so an `al.codeAnalyzers` entry that is not a built-in token and comes
  from the repository's own settings applies only after `al-explorer trust`. See
  [project trust](./project-trust.md).
- `al.enableExternalRulesets`, `al.ruleSetPath`, and `al.outputAnalyzerStatistics` apply to the
  official `alc` backend, where Microsoft defines their behavior, and do not alter this per-document
  bridge. `al.assemblyProbingPaths` reaches `alc` as `/assemblyprobingpaths:` and is also where both
  backends look for a named custom analyzer DLL.

## Verification

- `cargo test -p al-semantic --all-features` covers boundary validation, cooldown/restart state,
  cache integrity, serialization, managed initialization error propagation, and the
  disabled-feature behavior.
- `cargo test -p al-workspace --features semantic` covers workspace initialization, restart, and
  notification behavior.
- `AL_TOOL_PATH=<official-extension>/bin/<platform> AL_PACKAGE_CACHE_PATH=<project>/.alpackages make microsoft-contracts`
  loads the real Microsoft DLL and verifies initialization/health, compiler semantic diagnostics,
  unsaved-buffer type lookup, invalid-position rejection, member completion, shipped CodeCop loading,
  built-ins, and error codes. Set `AL_PACKAGE_CACHE_PATH` as well to exercise package-reference loading.
- `AL_TOOL_PATH=<official-extension>/bin/<platform> make record-methods` regenerates the checked-in,
  shared AL `Record` method catalog from Microsoft's `TableClass` metadata. Syntax highlighting and
  native verification consume that same catalog instead of separate hand-maintained lists.
- `scripts/check-release-hygiene.sh --full-regenerate` finds that same CodeAnalysis DLL below the
  pinned `AL_EXTENSION_PATH` and requires a byte-identical catalog as part of generated-asset CI.
- `cargo test -p al-workspace`, `cargo test -p al-analysis`, `cargo test -p al-test`, and
  `cargo test -p al-lsp --lib --features semantic` are the consumer finish gate. They prove that the
  lifecycle, hover/completion, diagnostics, test routing/runtime, and semantic-enabled LSP wiring
  compile and pass together. A passing bridge-only test is not considered sufficient.

The full finish gate and the package-backed live contract were last run successfully on 2026-07-21.
