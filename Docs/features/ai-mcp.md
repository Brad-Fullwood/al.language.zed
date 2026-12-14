# MCP Server

**Module:** `crates/al-lsp/src/server/mcp/`. **Status:** ✅ shipped

The extension registers a Zed context server named **AL Tools** that launches `al-lsp mcp` with the
binary LSP or DAP already resolved in this Zed session, or else the same resolution: the `dev/` copy
`make install` wrote, then the release tagged with the extension version, downloaded or reused from disk. The MCP server speaks newline-delimited JSON-RPC
2.0 over stdio (protocol version `2025-11-25`, with `2024-11-05` accepted for compatibility) and
forwards every tool call into the **same daemon dispatcher** the CLI uses, so MCP and the CLI give
the same answers. The `al_call` tool accepts any dispatcher method and its parameter object, so
every daemon method is available to MCP. The named tools are shortcuts for common workflows.

## Lifecycle

Standard MCP handshake: `initialize` (returns capabilities + serverInfo), `ping`, `tools/list`
(returns each tool's name, description, input schema, and result-specific output schema), and
`tools/call` (returns `{ content, structuredContent, isError }`). `structuredContent.outcome` says
what the operation achieved, and `isError` is set when it failed in whole or in part, see
[Outcome of a call](../reference/mcp-tools.md#outcome-of-a-call). On a tool call, `mcp/mod.rs`
looks up the tool, selects either the alias's mapped method or `al_call`'s requested method, builds
a daemon `Request`, calls `dispatch_request()`, and serializes the result.

At startup (`run_mcp`) the server applies [project trust](project-trust.md) before it reads the
project: until `al-explorer trust` records the project, its privileged settings are dropped and
named in the log and in the `instructions` the agent gets. At startup the server holds only that
configuration and the tool list. `initialize`, `tools/list` and `ping` answer without reading the
project's AL files. The first `tools/call` builds the index: the AL files, the symbol packages and
the toolchain search. Calls that arrive while it runs wait for the same build and share its
outcome, and a cancelled call does not stop it. A build that fails, for a broken `app.json` or a
folder over the file limit, is tried again by the next call, so a repair needs no restart. The
same holds for an `app.json` created after the server started. When the build ends, the dependency source index and call graph build
in the background. Without `--project`, the server uses its working folder, and when neither that
folder nor a folder above it holds an `app.json` it indexes nothing: every tool call answers with
an error that says no AL project was found. It starts no program at startup. The toolchain search reads `AL_TOOL_PATH`, the dotnet
tool store and then the `PATH` folders itself. It skips a relative `PATH` entry and a toolchain
inside the project folder, or inside the working folder when there is no project. Zed was seen to start this server
and let it index the project while Zed still had the project in Restricted Mode.

### Concurrency and cancellation

`tools/call` is dispatched as its own task, so lifecycle traffic, `ping` above all, is still
answered while a long call (a full `al_build`, a workspace wide `al_runtests`) runs, and a client can
tell a busy server from a dead one. One task writes the responses as whole frames, and they may
arrive out of request order, which JSON-RPC allows.
At most 8 `tools/call` requests run at once. Later calls wait for a free slot. The server holds at
most 256 running and waiting calls, whose request lines add up to at most 64 MB, and answers a call
over that at once with `isError: true` and a text that says the server is busy. `ping` is answered and `notifications/cancelled` is handled while they wait,
and a call cancelled while it waits does not start. A `tools/call` that reuses the `id` of a call
that is still running is refused with error code `-32600`, and the running call goes on and can
still be cancelled.
The tools that write files (format, the fix methods and `sortMembers`) write nothing when the file
changed on disk after the daemon read it, and answer an error that says to run the command again.
See "Files changed on disk" under [Transport](daemon-protocol.md#transport-al-protocol).
`notifications/cancelled` aborts the matching in-flight `tools/call` by `requestId` and sets a
cancel flag that the workspace file walks read between files. Work that has no such check finishes
after the cancel: a query running on a blocking thread, a running `alc` build or a live BC test
run. A cancelled call keeps its slot until its blocking work has returned, so the limit of 8 counts
that work too. Nothing is rolled back.

A call keeps its slot until its answer is written, so a client that reads slowly starts fewer calls.
At most 64 MB of tool answers and 8 MB of other replies wait to be written, or one frame larger than
that. While only tool answers are waiting, `notifications/cancelled` still works, and it also drops a
call whose answer waits for that room. An answer already queued is sent whole. Once 8 MB of other
replies are unread the server reads no further input until the client reads.

When the client closes its input, the server starts no waiting call, gives the running ones 2
seconds to answer and exits with code 0. When a write fails because the client closed the output, the
server starts no further call, cancels the running ones, waits at most 2 seconds for their blocking
work and exits with code 1, with the input still open.

Everything other than `tools/call` is handled in order on the reader loop.

Message framing follows the daemon transport: one JSON object per line, with a 64 MB cap enforced
*while* reading so an oversized client line cannot force an unbounded allocation before parsing.
A message with no `id` is a notification and is not answered. `"id": null` is treated as a request
(and answered) on both the lifecycle and dispatch paths. Tool arguments are validated against the
published input schema, including `minItems`/`maxItems` on array arguments.

## Tools

| MCP tool | Internal method | Parameters | What it does |
| --- | --- | --- | --- |
| `al_call` | selected at call time | `method` (string, required), `params` (object, default `{}`) | Call any method in the daemon's method catalog through one generic entry point. |
| `al_debug` | `debug` | `cmd` (required) plus command-specific debug parameters | Drive a persistent BC debug session: start, breakpoint, state, stack, locals/globals/expansion, evaluate, continue, step, history, and stop. |
| `al_snapshot` | `snapshot` | `action` (required) plus action-specific parameters | Snapshot debugging of a BC environment, see [snapshot-debugging](./snapshot-debugging.md): `start` needs `breakOnNext` and takes optional snappoints in `snaps`, status, finish to save the zip under `.snapshots`, list the sessions, show the stops of a zip. Production needs `allowProduction`. |
| `al_build` | `compile` | | Compile the project. Uses Microsoft's `alc` when the AL toolchain is found and the native emitter otherwise. `al.useOfficialCompiler` forces either. Returns success, diagnostics, `.app` path. |
| `al_downloadsymbols` | `downloadSymbols` | `source` (`nuget` or `server`, default `nuget`), `config` (launch configuration for `server`) | Download dependency symbol packages into `.alpackages`. |
| `al_symbolsearch` | `search` | `query` (string), `limit` (number, default 50 through MCP), `summary` (default true: name, kind, id and package only, false adds every member) | Fuzzy-search symbols across workspace and packages. |
| `al_getdiagnostics` | `lint` | `file` or `uri`, plus `text` for a file outside the project | Run diagnostics for an AL file. |
| `al_runtests` | `tests.run_auto` | | Discover and run tests. Returns per-method classified/actual routing and reasons. Pure-logic and supported workspace-record tests run locally, while unsupported/platform-dependent tests are reported as skipped (live BC needs a TestRunnerHub client, not built yet). When no test passed or failed, `success` is false and `noTestRan` and `noTestRanReason` say why. |
| `al_deadcode` | `deadCode` | | Find unused procedures, fields, and orphaned subscribers. |
| `al_sqlscan` | `sqlPatterns` | | Detect SQL anti-patterns (FindFirst/Get/CalcFields in loops, unfiltered FindSet). |
| `al_entrypoints` | `entrypoints` | `scope` (default `workspace`) | List procedures with no incoming calls. |
| `al_trace_event` | `trace` | `event` (string), `depth` (number, default 10) | Trace publisher→subscriber event propagation. |
| `al_impact` | `impact` | `symbol` (string, required, e.g. `Customer` or `Sales-Post.PostDocument`), `scope` (default `workspace`) | Answer "who consumes this symbol?" |
| `al_suggestevent` | `suggestEvent` | `query` (structured source/filter object) | Suggest integration events along an object, table, procedure, or event path. One `var` record parameter must match both `filterTable` and `filterField`. A table source without `filterTable` looks for the field on its own table. `objectKind` in each result names the publisher's kind. |
| `al_testclassify` | `tests.classify` | | Explain where every test runs and why. |
| `al_testcoverage` | `tests.coverage` | | Report qualified/transitive static call-graph coverage, including explicit unresolved overload targets. |
| `al_testsnapshot` | `tests.snapshot_capture` | `codeunitId`, `codeunitName`, `methodName`, `bcVersion`, `breakpoints` (`file`, `line`, optional `condition`), `outputPath`. Optional `config`, `timeoutMs` | Not available yet: needs the TestRunnerHub client, which is not built, and returns a 'not implemented' error. Intended: capture explicit breakpoint samples while one exact test method runs on live BC. |
| `al_testsnapshotreplay` | `tests.snapshot_replay` | `snapshotPath`, `bcVersion`. Optional `config`, `timeoutMs` | Not available yet: needs the TestRunnerHub client, which is not built, and returns a 'not implemented' error. Intended: re-run a baseline snapshot's exact test method on live BC and return divergences. |
| `al_depgraph` | `deps.graph` | `format` (`json` or `dot`) | Return the GUID-keyed current-manifest/package dependency graph. |
| `al_freeids` | `freeIds` | `kind` (object-kind keyword, omit for a summary with the numbers each kind uses in each range), `object` (table/tableextension/enum/enumextension, wins over `kind`), `count` (1 to 100, default 1), `includeUsed` (default false) | Pick the next free object ID, table field number or enum value ordinal inside the `app.json` idRanges. |

The tools that connect to Business Central (`al_debug`, `al_snapshot`, `al_downloadsymbols`,
`al_runtests`, `al_testsnapshot` and `al_testsnapshotreplay`) also take optional string parameters
`cliTenant` and `cliPurpose`. `cliTenant` is the tenant GUID the user typed. It is required for a
Business Central online target and is checked against the launch configuration. `cliPurpose` says
why the connection is made and is required for a customer tenant.

`al_debug` keeps state: the MCP process holds the workspace's `NativeDebugSession` between calls,
so an agent can work through one debugging session across many calls. See
[Debugging (DAP) & Business Central Runtime](./debugging-dap.md#mcp-debug-control) for every command
and for which steps belong to Zed's DAP launch flow and which to MCP.

The tool names match **Microsoft's AL agent tools** where possible (`al_build`,
`al_downloadsymbols`, `al_symbolsearch`, `al_getdiagnostics`, `al_runtests`), and add analysis tools
Microsoft's set does not have (`al_deadcode`, `al_sqlscan`, `al_entrypoints`, `al_trace_event`,
`al_impact`). `al_call` reaches every other shared operation without an MCP registration of its
own.

Named tools publish result-specific output schemas. Successful and failed calls can also include
structured agent diagnostics with stable codes, reasons, and recovery actions for missing package
symbols, source files missing from the index (`AL_AGENT_SOURCE_INDEX_INCOMPLETE`, repeated in a
second text block that starts with `Warning:`), missing live-BC configuration, a launch configuration that does not parse, unavailable
semantic-bridge enrichment, and package
navigation where the original AL source was not shipped. `al_call` has a generic result schema
because it forwards every method in the daemon catalog, each with its own result shape.

Tool results are compact JSON. A list method called through MCP without `limit` returns 50 rows
with `total` and `truncated`, and `impact`, `tableImpact`, `entrypoints`, `eventMap` and
`graphExport` default to `scope: workspace`. `object` and `byId` default to `signatures: true`,
one line per member. The [MCP tool reference](../reference/mcp-tools.md#result-size) has the
details. A `search` sent through MCP, by `al_symbolsearch` or `al_call`,
returns summaries unless it passes `summary: false`: three Base Application results take about
500 bytes instead of about 210 KB. The symbol index scans at most 60,000 names for a query that
matches the middle of a name. When a search stops there, its result has `complete: false` and
`truncated: true`, and a longer query or the start of the name finds the rest. A `trace` that
reaches 10,000 steps ends with a step whose `edgeType` is `truncated`, and its paged result has
`complete: false` too.

## Microsoft comparison

Microsoft exposes a similar AL tool surface for Copilot and agent integrations. This project keeps
the familiar names for common operations and also exposes dead-code, SQL-pattern, entrypoint, event,
and impact analysis. The MCP server (`al-lsp mcp`) runs the daemon's dispatcher in its own process, with its own workspace index and call graph, so it does not share memory or an index with the editor's language server or with an `al-explorer` daemon.
A session with the editor, the command line tool and an MCP client runs three al-lsp processes for one project: the language server, the daemon the command line starts, and the MCP server.

## Design

Routing MCP through the same dispatcher as the CLI keeps one implementation for both. `al_call`
makes dispatcher operations available without a separate registration, and the named tools, with
their own schemas, make common operations easier for an agent to find. The stdio transport works
with any MCP client.

## How to use

1. Install the extension. Zed resolves or downloads the same `al-lsp` binary for LSP, DAP, and MCP.
2. In Zed's agent panel, the **AL Tools** context server appears and its tools become callable.
3. Standalone: run `al-lsp mcp --project <path>` and connect any MCP client over stdio.

## Limitations

- Methods reached through `al_call` take the daemon's own parameters and have no MCP schema of
  their own. A named alias can be added where a schema helps an agent find an operation. Aliases do
  not decide which methods are available.
- `al_debug` requires a reachable, authenticated BC runtime. It controls the attached native debug
  session, while compile-and-publish remains part of Zed's DAP launch flow.
- MCP runs over stdio on Linux, macOS, and Windows. Zed's context-server callback gets a
  `Project` and no `Worktree`, so it cannot look up worktree settings. It uses the same resolution as
  LSP and DAP: the `dev/` copy, then the matching release.
