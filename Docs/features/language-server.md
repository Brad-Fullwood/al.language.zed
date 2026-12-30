# Language Server (LSP)

**Modules:** `crates/al-lsp/src/server/` (transport) + `crates/al-analysis/src/queries/` (logic).
**Status:** ✅ shipped

`al-lsp --stdio` is a native, Rust language server speaking LSP over stdio. The editor LSP path uses
LSP handlers directly over the shared workspace/queries modules (it does **not** go through the
daemon). This page covers the interactive language features. Analysis features (impact, dead code,
etc.) are in [analysis-and-insight](./analysis-and-insight.md), and refactorings are in
[code-actions](./code-actions.md).

## Advertised capabilities

From `server/lsp/mod.rs` `initialize`, the server advertises: **incremental** text sync, save (no text),
hover, completion (trigger chars `.` `:`), definition, **implementation**, references, document
symbols, document & range formatting, folding ranges, rename (with prepare), semantic tokens
(full + legend), CodeLens, inlay hints, signature help (trigger chars `(` `,`), workspace symbols,
code actions, and execute commands. Diagnostics are pushed, not pulled: `diagnostic_provider` is
`None` on purpose, because Zed pulls on every edit when a server offers it and each pulled answer
replaced the pushed set with a different subset. Beyond the standard methods it also serves the custom `experimental/runnables` request
used by Zed's runnables UI.

Text sync is `TextDocumentSyncKind::INCREMENTAL`: `did_change` applies ranged edits (with UTF-16
column handling) through `al-source`'s document store. A change notification without a range (a
full replacement) is applied by the same path, so clients that only send full text keep working.

### Client capability gating

The server adapts its responses to the client (negotiated at `initialize`):

- `textDocument.definition.linkSupport` → returns `LocationLink[]` vs `Location[]`.
- `textDocument.documentSymbol.hierarchicalDocumentSymbolSupport` → nested `DocumentSymbol[]` vs flat
  `SymbolInformation[]` (flattened by `al_analysis::lsp::flatten_document_symbols`, called from
  `server/lsp/mod.rs`).

## Feature reference

Each feature below names the query module that implements the (transport-agnostic) logic.

| Feature | Query module | Notes |
| --- | --- | --- |
| **Hover** | `queries/hover.rs` | Resolves member access → receiver type → member. Local procedure signature. In-scope variable with scope annotation. Workspace symbol via index or bridge. Falls back to the semantic bridge (`type_at`). |
| **Completion** | `queries/completions.rs` | Context-driven (member / enum `::` / type `:` / default). Member completion via `resolution::resolve_expression_type` + builtin methods. Type position offers builtin types + workspace tables/enums/codeunits/interfaces (capped). The default (statement) context offers keywords, implicit variables, local procedures, variables in scope, builtin functions (`Message`, `Error`, `Format`) and static system objects (`Database`, `Session`, `System`), and no object or builtin type names. Has a cached "blank completion at top level" fast path. Falls back to the bridge (`completions_at`). |
| **Go to definition** | `queries/definition.rs` | Member → receiver type → member def. Object name → workspace or package symbol. Local var. Same-file procedure. Can synthesize a **virtual file** to navigate into `.app` package symbols. |
| **Find references** | `queries/references.rs` | Searches include event-subscriber string literals and skip files that cannot contain the identifier. A local variable, parameter or named return value is searched in its own procedure or trigger only. A parameter of a procedure with an event attribute is searched in every file. Dedups exact spans. Runs on the blocking pool, and a cancelled request stops the walk between files. |
| **Rename / prepare rename** | `queries/rename.rs` | Produces a `WorkspaceEdit`. Local variables, parameters and named return values are renamed only within their procedure to avoid clobbering same-named identifiers elsewhere. A rename is refused when the new name is already declared, or when a use of either name would then refer to another declaration (`rename/capture.rs`). The refusal names the file and line of that use. Cross-file symbols rename workspace-wide. A test handler is also renamed in the `[HandlerFunctions('A,B')]` lists of its codeunit (`rename/handler_list.rs`), and find references lists those places. Two spellings are one name where Microsoft's compiler says so (`al_syntax::same_identifier`): `"über"()` calls `"Über"`, and `İ` is not `i`. Symbols declared in a symbol package (objects, fields and procedures of dependencies) are not renamed, since their declaration is read only. A new name that Microsoft's compiler refuses is refused with the rule (`rename/new_name.rs`): it is empty, holds a line break, takes more than 120 UTF-16 units as written, or is the name of an object such as a table or codeunit and has more than 30. A name that needs double quotes gets them. An occurrence that has them keeps them, unless they make the name too long. `al-explorer rename` writes every file or none (`al-explorer/src/cli/commands/lsp/workspace_edit.rs`): it refuses a file that changed since the daemon read it, a symbolic link and a read-only file, and it restores the files already written when a later one fails. A file saved during the rename keeps the save, and the error names it. |
| **Document symbols** | `queries/symbols.rs` (+ `al-syntax/src/symbols/`) | Hierarchical outline (object → procedures/triggers/events/fields/keys/enum values/controls). |
| **Workspace symbols** | `queries/search.rs` | Case-insensitive substring search across objects and child members. |
| **Semantic tokens** | `queries/semantic_tokens.rs` (+ `al-syntax/src/tokens.rs`) | Full-document, delta-encoded. `spawn_blocking`. |
| **Inlay hints** | `queries/inlay_hints.rs` | Parameter-name hints at call sites (default on) and return-type hints on procedures (default off), with type-aware overload resolution. Uses cached doc symbols where available. |
| **CodeLens** | `queries/code_lens/` | Reference-count lenses on procedures/triggers/events. Profiler lenses (`⏱ Xms · N samples`, `~Xms` for a time estimated from hit counts) when an `.alcpuprofile` is loaded. Test status lenses (NotRun/Running/Pass/Fail/Skip) on `[Test]` procedures, carrying a `TestTarget`. |
| **Signature help** | `queries/signature.rs` | Parameter list with active-parameter highlight. Overload picked by parameter count, widest as fallback. |
| **Formatting / range formatting** | `server/formatting.rs` (+ `al-syntax/src/formatting/`) | Takes indentation from the request's `tabSize`/`insertSpaces` and the rest from the `al.formatting.*` settings. Range formatting uses whole-document indent context. `al-explorer format` reads `.alformat.json` through `queries/format.rs` instead. |
| **Folding** | `queries/folding.rs` (+ `al-syntax/src/folding.rs`) | Blocks, procedures, comment runs. |
| **Diagnostics** | `queries/diagnostics.rs` + `server/diagnostics.rs` | Two-phase (below). |

### Two-phase diagnostics

`server/diagnostics.rs` runs diagnostics in two phases:

1. **Phase 1** reports tree-sitter parse errors. Opening a file queues its exact text and
   version immediately, so the editor can open another file while the compiler is busy.
   Edits use a **400 ms debounce** per document. An edit supersedes that file's queued work
   and leaves other files alone.
2. **Phase 2 (async):** the .NET CodeAnalysis bridge (`analyze`) for compiler-grade diagnostics,
   gated by `al.enableCodeAnalysis` / `al.backgroundCodeAnalysis` / `al.diagnosticsTrigger` /
   `al.diagnosticsScope`. Results are merged and published when ready.

With `al.diagnosticsScope: "project"`, a keystroke refreshes only the edited file on the 400 ms
debounce. The whole-workspace republish runs on a longer (5 s) debounce after a typing burst and on
every save.

### What the project pass reuses

The project pass keeps each rule's result per file and recomputes only the files whose parse
changed. A file's entry is keyed on the parse the parse cache holds for it (an `Arc`, compared by
pointer) and on the inputs the rule reads from other files. When those inputs change, every file
is recomputed once.

| Result | Read from other files | Code |
| --- | --- | --- |
| Call rows of the call graph | the insight graph, the symbol index generation | `al-workspace/src/call_rows.rs` |
| Transaction effects (`AL-NL003/4`) | the insight graph | `queries/transaction_lint.rs` |
| Parse errors and file lint rules | nothing | `queries/diagnostics.rs` |
| Table binding findings | package tables, workspace table names | `queries/diagnostics.rs` |
| Obsolete call findings | obsolete names, workspace methods, package generation | `queries/obsolete_usage.rs` |
| Architecture violations | the `.alarch.json` rules | `queries/arch_lint.rs` |
| Code lens declarations and reference sites | package and symbol generations, every file's declarations | `queries/code_lens/references.rs` |

A body edit keeps the insight graph, so the call graph is rebuilt from the stored rows of the other
files. The pass takes its snapshot under the workspace generation read guard and computes without
it, so a `didChange` is applied while it runs. A result computed while the workspace moved is
dropped and the pass runs again. Its third attempt holds the guard. A cancelled pass stops between
files and stores nothing.

The pass sends `publishDiagnostics` only for a file whose diagnostics or document version changed
since the last send (`al-workspace/src/sent_diagnostics.rs` keeps one hash per URI), and an empty
list for a file whose findings went away. Reopening a document and a settings change send every
file again. Each send takes the publication lock on its own, so a single document publish waits for
one send and not the whole pass.

Code lens reference counts use the same per file entries and run without the generation read guard.

The server pushes diagnostics (`publishDiagnostics`). It does not advertise pull
(`textDocument/diagnostic`) or workspace diagnostics, for the reason given in
`server/lsp/mod.rs` at `diagnostic_provider: None`. The pull handlers remain for clients that call
them without the capability and compute both phases synchronously. Diagnostic messages are enriched with descriptions from the
bridge's error-code catalog. Virtual symbol-cache files are skipped.

### Document lifecycle correctness

`did_change` applies edits and reads text under a single write lock, warns on out-of-order versions
rather than erroring, and cancels only *that document's* stale debounced diagnostics. Requests that
call the semantic bridge (hover, completion, inlay hints) take the workspace generation read guard
only long enough to capture a document snapshot and release it before awaiting the bridge, so a slow
bridge call cannot queue a `did_change` writer, and every reader behind it, for seconds.
`did_close` aborts pending diagnostics and clears state. `did_save` always re-publishes.

When the client supports dynamic registration, the server registers watchers for `**/*.al`,
`**/app.json`, `**/.zed/debug.json` and `**/.vscode/launch.json` on `initialized`.
`workspace/didChangeWatchedFiles` then re-reads each `.al` file created, changed or deleted outside
the editor, so a branch switch or a code generator reaches the index without the files being opened.
The last event for each path in a batch wins. The server reads files, parses changed text and
extracts declarations while requests can still use the previous index. It publishes the batch
under the generation lock, excluding open buffers and paths superseded by a newer notification.
If a different writer replaced a file during staging, the server checks the disk again before
applying that change. Debug logs include read, lock wait and publication times.

The server reads the project's `app.json`, `.zed/debug.json` and `.vscode/launch.json` at
initialization, on `al.reindex`, when the watcher reports a change to one of them, and before each
`workspace/executeCommand`. After initialization the daemon's rule applies (see
[daemon protocol](daemon-protocol.md)): the files are hashed by content and read again when the hash
changed, and a manifest that no longer parses leaves the one read before in use. An edit to
`application` or a dependency therefore reaches the next `al.downloadSymbols`,
`al.downloadSymbolsServer` or `al.downloadSymbolsNuget` without a reindex. A watcher event for the
`app.json` or debug configuration of an app in a subfolder of the project is ignored. A folder that had no `app.json` at startup is loaded as a
project on `al.reindex`. The symbol package folders are listed again on `al.reindex`, after a symbol
download and when a package setting changes, so a package copied into `.alpackages` by hand is
loaded by `al.reindex`. A symbol package that cannot be read is skipped with a warning at
startup and on `al.reindex`, and the other packages load.

## LSP execute commands

`execute_command` in `server/lsp/mod.rs` matches the command. The handlers are in `server/commands.rs` and `server/workspace/`:

| Command | Effect |
| --- | --- |
| `al.downloadSymbols` / `al.downloadSymbolsNuget` | Download dependency symbols from NuGet into `.alpackages` |
| `al.downloadSymbolsServer` | Download symbols from the BC server (from `launch.json`) |
| `al.clearSymbolCache` | Remove the on-disk virtual-file/symbol cache |
| `al.formatFile` | Format a document and apply the edit |
| `al.sortMembers` | Sort the members of a document, or show why it cannot be sorted safely |
| `al.lintFile` | Re-publish diagnostics for a file |
| `al.getStatus` | Health snapshot JSON (version, bridge presence, toolchain, indexed counts) |
| `al.doctor` | Check the server, the project, ALTool, the .NET SDK, the index and whether a task finds `al-explorer`, and open the report. Also the code action "AL: Doctor" |
| `al.reindex` | Re-run workspace init in the background (aborting any in-flight reindex) |
| `al.compile` | Build the project (`alc` when the toolchain is found, else the native emitter, `al.useOfficialCompiler` forces either) |
| `al.applyRecommendedSettings` | Add the recommended AL settings that the Zed settings file (`~/.config/zed/settings.json` on Linux) does not set yet, keep the values it already sets, add `al-lsp` to the AL language servers, keep a `.bak` copy of the old file, and write through a symbolic link |

Zed starts the server only after you trust the project in Zed's Restricted Mode dialog ("Trust and Continue"). On the first open of an AL project with no AL settings in Zed, the server asks once whether to add the recommended settings to Zed's settings file. Project diagnostics start while the question is open. After that question the server says once per user when the AL tasks would not find `al-explorer`, with the install step (`server/first_check.rs`). When symbol packages are missing, the download prompt names the first missing dependency and the version requested in `app.json`. Project diagnostics can start before you answer.

### CodeLens command IDs

CodeLens entries invoke `al.findReferences`, `al.showProfiler`, `al.runTest`, `al.showSubscribers`
and `al.showEventSource`. All five are registered execute commands and reuse the same reference,
profiler, test and event services as the other entry points. `al.runTest` runs the test through the
daemon's `tests.run_batch`: a local test runs and its result is stored, a test that needs Business
Central is reported as skipped.

## Microsoft comparison

| Aspect | This project | Microsoft AL extension |
| --- | --- | --- |
| Implementation | Rust, in-process, on every OS Zed runs on | .NET AL Language Server, VS Code-coupled |
| Interactive latency | native parse + cached workspace + debounced bridge | server round-trips. Bridge is the only diagnostics source |
| Diagnostics source | native syntax + optional CodeAnalysis bridge | CodeAnalysis only |
| Alternative server | `al.useOfficialLsp` starts altool's `launchlspserver` in place of al-lsp (partial, see below) | n/a |
| Editor portability | reused across Zed/CLI/MCP/daemon | VS Code-specific |

For compiler-grade semantics the project keeps the semantic bridge for diagnostics, hover and
completions. See [semantic-bridge](./semantic-bridge.md).

`al.useOfficialLsp` (and `al-lsp --official-lsp`) replaces the al-lsp process with altool's
`launchlspserver`, Microsoft's AL Language Server for agentic AL development (altool v17 or
later, found through `AL_TOOL_PATH`). It is a different server from the one the VS Code AL
extension runs (`Microsoft.Dynamics.Nav.EditorServices.Host.dll`). It gives hover, go to
definition, references, rename, formatting and completion. It does not give diagnostics, code
actions, code lens or inlay hints, and the Zed extension does not forward `al.*` settings to it.

Starting `Microsoft.Dynamics.Nav.EditorServices.Host` (the VS Code server) is not built.

## Cache root and index threads

Every on-disk cache (`index`, `symbols`, `semantic`, `oauth`, `reports`) lives under one root:
`AL_LSP_CACHE_DIR` when set, otherwise `<user cache dir>/al-lsp` (`XDG_CACHE_HOME` is honoured on
Linux). The daemon logs the root at start. Test binaries built by cargo use a private temp directory
unless `AL_LSP_CACHE_DIR` is set, so `cargo test` does not touch the editor's cache.

Index building runs on its own pool of `max(2, cores / 2)` threads, at most 4, at nice 10. The
`al.indexThreads` setting overrides the count. A daemon refuses to start for a `--project`
directory that has no `app.json`. The CLI starts the `al-lsp` that sits beside its own executable
before it looks on `PATH`.

## Why this approach

Native parsing + a cached workspace model means most language requests are answered from in-memory
indexes without a compiler round-trip, and the slow compiler-grade work (the bridge) is debounced and
isolated so it never blocks typing. The transport-boundary rule means the very same query code serves
the editor, the CLI (`al-explorer hover/definition/references/...`), and MCP clients, so all three
give the same answers.

## Which al-lsp the extension runs

The Zed extension resolves `al-lsp` in this order:

1. `dev/al-lsp` in the extension's work directory (`$XDG_DATA_HOME/zed/extensions/work/al`
   on Linux, default `~/.local/share/zed/extensions/work/al`). `make install` builds `al-lsp`
   and `al-explorer` with the `editor` cargo profile (release optimisation without LTO, in
   `target/editor`), copies them and the bridge there and writes `dev/BUILD`, the
   `al-lsp --version` line of the copy, after checking that the copy reports it. The debug build
   is not installed: on a 146 file project its native pass took 11 to 40 s against 1.2 to 2 s,
   so the edited file got no diagnostics until typing stopped, and it used up to 2.8 times the
   CPU of a release build. Uninstalling the extension in Zed clears `extensions/work/al/`
   (including `dev/al-lsp`), so run `zed: install dev extension` (or **Rebuild** in Zed's
   Extensions panel) before `make install`, or run `make install-files` afterward if already built.
2. The GitHub release tagged `v<extension version>`. The first launch in each session
   checks the cached binaries, bridge and other archive files against the saved release
   listing. It downloads a replacement only if the local copy fails the check or is
   missing. A working cache starts offline. To switch from `make install` to this route,
   quit Zed and move `dev/` out of the work directory first.

`al-lsp` on `PATH` is not consulted. The extension passes `--extension-build
<version>+git.<commit>[.dirty]` on every launch. `al-lsp` (`crates/al-lsp/src/extension_build.rs`)
compares version and commit with its own build. For a release download (an `al-lsp-v<version>`
directory) it compares the version only, because the release is built from the tag and the
extension from whatever the clone has checked out. On a mismatch it logs one line at start and
sends one `window/showMessage` warning after `initialize` that names its build, its path and the
extension build, and says what to do: `make install` on Linux and macOS, a clone of the release
tag on Windows and for a release download. A matching build, or no flag, is silent. Unknown flags
are ignored by `al-lsp`, so an older binary still starts.

## Log and project state

Every `al-lsp` process (editor server, daemons, MCP) appends to
`$XDG_DATA_HOME/al-lsp/logs/al-lsp.log` (`~/.local/share/al-lsp/logs` by default). Each line
carries `pid=<id>` after the timestamp, so the lines of one process can be picked out. The log
shows the scheme, host and port of a feed or server URL. It omits user details, paths, queries
and fragments. HTTP errors use the same shortened URL. A sign-in message, which can hold a
device code, goes to the editor (`window/showMessage`), the `messages` of an `authenticate`
answer or a terminal on stderr. The log records only that a message was sent.

The daemon uses a supplied token or a cached sign-in for debugging, snapshots,
live tests and environment version checks. It can refresh the cache during
those requests. It never opens a login prompt for them. Daemon login and
server symbol downloads also use the cache when the daemon has no terminal.
If sign-in is needed, run `al-explorer authenticate login --ask-tenant` in a terminal
and retry the request.

A daemon request that does not decode
is logged by the class and position of the error and its numeric id. State that
belongs to one project, such as `test-results.json`, lives in `$XDG_DATA_HOME/al-lsp/<hash of the
project root>/` with a `project-root` file naming the project. At start `al-lsp` removes those
directories whose project folder has been missing at every start for 30 days. A folder on a drive
that is not mounted counts as missing, so its history survives a month away. Directories written
before the `project-root` file existed name no project. They are removed 30 days after this
version first sees them, unless the project is opened in between, which writes the file. The
check runs at most once a day.

## How to use

Place the caret on a field name in a table declaration and choose **Go to
Implementation**. For example, select `"Route Code"` on line 8 of the
[dispatch fixture](../../crates/al-explorer/tests/fixtures/Dispatch.al). The two
destinations are the assignment on line 17 and the subscriber's `Validate` on
line 29.

The search uses indexed workspace source, including unsaved edits. It returns
direct assignments and recognised `Validate` and `ModifyAll` writes. Reads,
unresolved references and dynamic `RecordRef` lookups are excluded. An ambiguous
field or one without a known writer gives no destinations. On an interface
name the command still finds implementing codeunits.

In Zed, these features work automatically once `al-lsp` is resolved. The terminal exposes the listed
CLI query subset through `al-explorer hover|definition|references|signature|completions|symbols|
folding|tokens|rename|hints <file> [pos...]`. `textDocument/implementation` is served by the LSP as
well (and advertised as a capability). `codeActions` is additionally reachable through MCP
`al_call`. See [cli-and-tui](./cli-and-tui.md) and the
[LSP command reference](../reference/lsp-commands.md).

From MCP, `al_call` exposes the daemon equivalents (`hover`, `definition`, `references`,
`implementations`, `completions`, `signatureHelp`, `rename`, `documentSymbols`, `foldingRanges`,
`semanticTokens`, `inlayHints`, and `codeActions`) with the same workspace/query implementation.

## Compatibility boundaries

- `workspace/diagnostic` is not advertised (see above) and answers only a client that calls it anyway. It reports native syntax/project/call-graph diagnostics for every indexed
  workspace file and Microsoft bridge enrichment for open documents. This is a deliberate latency
  boundary: exact whole-project Microsoft semantics use the explicit official compile backend
  instead of issuing one serialized CLR compilation for every unopened file.
- References and subscribers inside `.app` dependencies come from the AL source a package embeds.
  A package without embedded source carries public API metadata and no call-site bodies.
- No settings-schema autocomplete in v0.5.4: the extension builds against Zed extension API 0.7 (see
  the [settings reference](../reference/settings.md)).
