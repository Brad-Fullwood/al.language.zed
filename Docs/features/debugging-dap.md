# Debugging (DAP) & Business Central Runtime

**Modules:** `crates/al-dap/src/dap/`, `crates/al-dap/src/native_debug.rs`, and
`crates/al-bc/src/` (`bc_client.rs`, `http_auth.rs`, `launch.rs`, `profiling.rs`, `snapshot/`) +
`crates/al-lsp/src/server/daemon/debug_dispatch.rs` (CLI/MCP control plane) + `src/dap.rs` (Zed
glue) + `debug_adapter_schemas/al.json`.
**Status:** ✅ shipped (core flow). Every field advertised by the native schema is
consumed by Zed or the native adapter (Microsoft launch keys outside the schema are ignored, see Limitations)

The debugger is a **native Rust Debug Adapter Protocol (DAP) server** that talks directly to a
Business Central server over SignalR + REST, with no Microsoft `EditorServices.Host` (it remains
available as a legacy fallback that needs a manual wrapper on Linux, see Limitations). Zed launches `al-lsp --dap`. The adapter selects the shared verified
build (`alc` when the toolchain is found, else native, or the persisted `al.useOfficialCompiler` choice), publishes the
manifest-selected `.app`, connects to BC's debug hub, and drives breakpoints/stepping/inspection.

The `al-lsp mcp` server exposes the debugger through the stateful `al_debug` tool. An MCP client can
retain a debug session
across tool calls, attach, set conditional breakpoints, inspect the call stack, locals, globals, and
structured values, evaluate AL expressions in a selected frame, continue, step in/over/out, inspect
breakpoint history, and stop the session. MCP does not tunnel opaque DAP frames: both entry points
share the same native BC debug implementation, so clients receive structured JSON results and the
runtime behavior does not fork into a second debugger.

## Architecture

```
Zed ─────── DAP/stdio ──────► native_dap/ ───────────► BC REST + SignalR
                                                         (/dev/apps, /dev/DebuggerHub)
MCP client ── al_debug ─────► debug_dispatch.rs
                                  │
                                  └── persistent NativeDebugSession ──► BC SignalR
                                                                      (/dev/DebuggerHub)
```

| Layer | File | Role |
| --- | --- | --- |
| Native DAP server | `dap/native_dap/` | the Zed-facing stdio DAP server. Compile→publish→connect→drive |
| DAP wire types & framing | `dap/protocol.rs`, `dap/framing.rs` | `Content-Length` framing (8 KiB header cap, 20 MB body cap), `seq` patching |
| DAP subprocess client | `dap/client.rs` | (legacy path) spawn + route a DAP subprocess by `request_seq` |
| BC debug session | `dap/bc_debug/` | SignalR (WebSocket) client to `/dev/DebuggerHub` |
| Config | `dap/config.rs` | parse launch config (on-prem vs cloud, auth) |
| Launch config reading | `al-bc/src/launch.rs`, `al-types/src/jsonc.rs` | read `launch.json` with comments and trailing commas |
| High-level session | `native_debug.rs` | wrap session, breakpoint registry, 10k-entry hit history |
| MCP control plane | `server/daemon/debug_dispatch.rs` | stateful structured commands shared by CLI and MCP |
| MCP tool | `server/mcp/mod.rs` (`al_debug`) | schema mapped to daemon method `debug` |
| BC REST | `bc_client.rs` | publish `.app` and RAD delta via `POST dev/apps` (size caps + secret redaction) |
| TLS helper | `http_auth.rs` | client builder. Warns loudly when cert validation is disabled |
| Profiling | `profiling.rs`, `bc_debug/snapshot_capture.rs` | start/status/stop through the snapshot debugger (ExecutionContext 2), parse `.alcpuprofile` hotspots |
| Snapshots | `snapshot/` | snapshot debugger zip reader, session store and saved zips |

## DAP requests implemented

`initialize`, `configurationDone`, `launch`, `attach`, `setBreakpoints` (incl. **conditional**),
`continue`, `next`, `stepIn`, `stepOut`, `threads` (single "AL Thread"), `stackTrace`, `scopes`
(Locals + Globals), `variables`, `evaluate` (watch), `disconnect`, `terminate`. `pause` returns an
explicit error, because **BC's debug hub has no pause-while-running API**. Requests for
`setFunctionBreakpoints`, `setVariable`, `completions`, `restart`, and `stepBack` also receive
command-specific failure responses. They are never silently acknowledged. Events emitted: `initialized`,
`stopped`, `output`, `al/openUri` (browser launch), `breakpoint` (reason `changed`), `terminated`.

Advertised capabilities include conditional breakpoints, evaluate-for-hovers, terminate, and delayed
stack-trace loading (`stackTrace`'s `startFrame`/`levels` are honored: the response pages the real
stack instead of always returning every frame from 0). Function breakpoints, set-variable, completions,
restart/restart-frame, and step-back remain explicitly `false`.

`setBreakpoints` calls that arrive before `launch`/`attach` (Zed sends these during the DAP
configuration phase, right after `initialized`) are queued per source rather than answered as
permanently failed: the response reports `verified: false` with a "not started yet" message, and once
the session starts each queued breakpoint is resolved/added on BC and a `breakpoint` event updates its
verification. The queued response gives each breakpoint an id, and the `breakpoint` event sent after the session starts carries the same id.

That capability boundary is based on the installed Microsoft AL 17.0.2273547 EditorServices protocol
assembly and its live `HubBasedDebuggerService` contract, not on DAP type names alone. Its protocol
metadata contains the stack/variables/watch request family used here (`GetVariablesAsync`,
`GetWatchNodeAsync`, and stack-frame conversion), while the reference adapter's completions
request is an editor-workspace/LSP round trip rather than a Business Central hub operation. Its
initialize result also advertises restart even though that assembly registers no restart request
handler and exposes no live restart hub method. The native adapter therefore does not advertise
either feature until it can provide the full behavior itself.

## How launch/attach works

**Launch** (`native_dap/`):
1. **Compile** through the shared build service: `alc` when the toolchain is found, else verified native.
   `al.useOfficialCompiler` in persisted project settings forces either. A native build needs
   `allowUnverifiedNative: true` in the launch configuration. Without it the launch stops before the
   compile and names the missing toolchain and the field, as `publish` does.
2. **Authenticate** (OAuth callback / env token).
3. **Publish** the `.app` to BC (`POST …/dev/apps`). A missing `.app` fails the launch with a clear
   error rather than silently debugging a stale build.
   The `tenant` must be the tenant GUID and listed in the tenant registry, see
   [project trust](project-trust.md#tenant-registry-and---tenant). `tenantPurpose` names the issue for a customer tenant.
4. **Connect** SignalR to `/dev/DebuggerHub`. Launch makes no `Attach` call: Microsoft's launch handler passes
   `attachOptions = null` (`DebugAdapterLaunchRequestHandlerBase.cs:89`) and the `debuggingcontext` and `sk`
   values of the browser URL bind the session (`HubBasedDebuggerService.cs:245-248`).
5. Optionally **open the browser** at the debug-context URL when `launchBrowser` is set. Like Microsoft's
   connection context (`HubBasedService.cs:77-93`), the URL carries `connectioncontext`, `debuggingcontext`,
   `sk` (the hub connection id) and `ApplicationGatewayAffinity` (the negotiate cookie, escaped once more by
   `Uri.EscapeDataString`). In one run on the CDX Sandbox without the affinity value, BC did not bind the
   browser session to the hub connection. The URL differs from Microsoft's in three further details, see Limitations.
6. When the hub reports `HubConnected` or `OnAttachedToConnection`, send the DAP `initialized` event
   (`HubBasedDebuggerService.cs:117-120,148`, `DebuggerService.cs:119-122`). On a cloud launch BC sends
   `HubConnected` once the browser session opens. The client then sends its breakpoints and
   `configurationDone`. BC answers `AddBreakpoint` with null before that point.
   `breakOnError` and `breakOnRecordWrite` travel in `DebugAdapterConfigurationDone`, not in an attach.

**A web service attach after a publish:** call the app's API once before attaching. On BC 29.1 the first
request to the API after a publish binds the debugger and detaches it about 20 ms later, without a
stop, and still answers 200 (3 of 3 attempts). After one earlier call the attach stopped at the
breakpoint (2 of 2).

**Attach** skips compile/publish and connects to an existing session. It calls the hub's `Attach` with
`breakOnNextClient`, `sessionId` and `userId`, then sends `breakOnError`/`breakOnRecordWrite` in
`ConfigurationDone` like launch.

## BC SignalR integration (`bc_debug/`)

The hub URL follows Microsoft's adapter. In the cloud it is
`https://api.businesscentral.dynamics.com/v2.0/{environment}/dev/DebuggerHub` with no tenant segment
(`CloudHttpClientFactory.cs:137-158`, `DebugAdapterStartRequestHandler.cs:133-137`), on premises
`{server}:{port}/{instance}/dev/DebuggerHub`. The query parameters are those of
`HubBasedDebuggerService.OpenConnectionAsync` (`HubBasedDebuggerService.cs:176-200`): `tenant` (on premises
only), `sessionId` (when set and not -1) and `userid` (both only for an attach, they come from the attach options),
and `Authentication=Bearer <token>`. Negotiate and the WebSocket both carry them, and the affinity cookie
that negotiate sets is sent on the WebSocket (`HubBasedService.cs:57-58`). Not sent: `deploymentId` (no
configuration field), application family and sovereign cloud hosts. Not yet checked against a live service.

A from-scratch SignalR (protocol v1) client: negotiates (`/negotiate?negotiateVersion=1`, validating
the negotiated version and `connectionToken`), opens a WebSocket with the record-separator handshake,
and runs reader/writer tasks. Every hub request uses the C# property names (PascalCase, for example
`BreakOnNextClient`, `ObjectNumber`, `Line`) and integer enums, because Microsoft's client registers Newtonsoft
with `DefaultContractResolver` (`AspNetCoreSignalRFactory.cs:24-27`). A test compares the serialised frame bytes
with frames built from the decompiled types. Hub methods invoked are a subset of the ones in `HubBasedDebuggerService.cs:34-79`. Invoked: `Attach`,
`DebugAdapterConfigurationDone`, `AddBreakpoint`/`RemoveBreakpoint`/`UpdateBreakpoint`,
`GetVariables`/`ExpandNode`/`ExpandGlobals`/`GetWatchNode`, `SetBreakpointResponse`
(0=continue, 1=step-over, 2=step-in, 3=step-out), `StopDebugging`. Server
Not invoked: `AddBreakpointByName` and `AddBreakpointByNameAndNamespace` (Microsoft uses them for interface
objects only), `GetSource` and `GetSourceContent`, `GetNstSessionInfo`. There is no client call named
`GetStackTrace`, `TerminateSession` or `IsAlive`. Server
callbacks handled: `Break` (→ `stopped`), `IsAlive` (answered with the `AcknowledgeIsAlive` hub call), `HubConnected`, `OnAttachedToConnection`,
`OnDetachedFromConnection` (→ `terminated`), `OnFatalDebuggerException` (→ `output`).
`Break`'s stop reason is derived rather than hard-coded: a non-empty message argument means BC broke on a runtime
error (`stopped.reason = "exception"`, with the message surfaced in `stopped.text`). Otherwise the
reason is `"step"` when the last client action was step over/in/out, and `"breakpoint"` otherwise.
`stackTrace` answers from the `StackFrame[]` of the last `Break` callback, kept in the session, as
Microsoft's client does (`DebuggerService.SetExecutionState`). Microsoft has no `GetStackTrace` hub
method. A `StackFrame` has `MethodName`, `ObjectId` (`ObjectType`, `ObjectNumber`), `ObjectName` and
`StatementSpan` (`From`, `To`, each with `Line` and `Column`) and nothing else, and only those are
read. Lines and columns follow Microsoft's `ConvertClientLineToDebuggerLine` (DebugHelper.cs:105-112):
add 1 when the client sent `linesStartAt1` (or `columnsStartAt1`) and the value is above 0. Breakpoint
lines go the other way with `Position.Create` (subtract 1). In a file that declares two or more objects BC counts
lines inside each object's own compilation unit (the `using`/`namespace` header, then the object with its leading
comments), so the line also moves by an object offset: `DocumentHelper.cs:25-66` adds it to breakpoint lines
and `DebugAdapterStackTraceHandler.cs:80-101` takes it off stack frame lines. The offset is computed by
`object_line_shift` from `GetDebuggerLineOffsetForNode` (CodeAnalysis `SyntaxNodeExtensions`). A one-object file
has offset 0. Not yet checked against a live service with a break on a line in the second object. The MCP path treats its clients as
one-based.

**Debugger version.** `connect` reads `debuggerVersion` from `GET dev/metadata` (`ServerInfo.cs:11-12`,
`ServerInfoApiClient.cs:27-29`) and keeps its major part, as Microsoft does
(`DebugAdapterStartRequestHandler.cs:69-72`). It selects the call shape, with no second try: `Attach` is refused
below major 3 (`DebugAdapterAttachRequestHandler.cs:33-36`), `DebugAdapterConfigurationDone` has no
arguments up to major 1 and sends `DebugOptions` after (`HubBasedDebuggerService.cs:264-269`), `GetWatchNode`
has the `WatchOption` argument from major 4 (`:349-353`), and `DebugOptions` carries the legacy
`BreakOnError`/`BreakOnRecordWrite` booleans below major 5 and only the behaviour values from major 5
(`DebugAdapterStartRequestHandler.cs:69-119`). `SkipSystemTriggers` is always sent as true, the
`DebugOptions` default, and has no launch.json field. A metadata body without a parsable version uses the newest
shapes with a warning. Not yet checked against a live service.

### Engineering details worth knowing

- **Breakpoint serialization:** the breakpoint mutex is held across remove→add→store so
  concurrent `setBreakpoints` can't orphan BC breakpoints. Each breakpoint resolves to (ObjectType,
  ObjectId) from its own line, the last object declared at or above it, via the workspace index, so
  a file that declares more than one object sets every breakpoint on the right one. A
  `setBreakpoints` call clears a file's previously tracked breakpoints even when none of its
  requested lines resolve to an object.
- **Per-operation timeouts:** `StopDebugging` 10 s,
  breakpoints and step/continue (`SetBreakpointResponse`) 30 s, stack and variables 30 s,
  `Attach`/`DebugAdapterConfigurationDone` 120 s, any other hub method 60 s.
- **Lock discipline:** clone the session `Arc` inside the lock, drop the lock, then await.
- **Bounded event channel** (4096 messages, overflow dropped with a warning) with a dedicated
  unbounded channel for `Break` events so a paused breakpoint is never dropped under back-pressure.
  Completion replies to `invoke` have their own 32-entry channel.
- **`configurationDone` order:** BC rejects `DebugAdapterConfigurationDone` before the hub reports
  `HubConnected` or `OnAttachedToConnection`. The adapter therefore sends `initialized` only after that callback, as
  Microsoft's does (`DebuggerService.cs:119-122`), and calls `configurationDone` once. It has no retry
  and no second call without arguments. A rejection is an error response to the client's request. The
  MCP path (`NativeDebugSession`) sends the call once after the callback and reports a rejection as an
  error on every later command.
- **Security:** REST size caps (500 MB upload / 16 MB JSON / 500 MB binary), error-body redaction of
  bearer tokens/passwords/secrets, and a loud warning whenever TLS cert validation is disabled.

## Profiling & snapshots

- **Profiling (`profiling.rs`):** `profile start|status|stop` use the snapshot debugger REST API
  (`snapshotdebugger/attach` with ExecutionContext 2, then `status` and `finish`), the same client as
  snapshots. A sampling profile (`--kind sampling`, the default, interval 50, 100 or 150 ms) needs
  snapshot API version 3.0 and `stop` saves `<context>.alcpuprofile` from the zip. An instrumentation
  profile (`--kind instrumentation`) returns a snapshot zip that is saved but not converted to an
  `.alcpuprofile`, because the conversion needs the AL compilation. `snapshot show <zip>` reads it.
  `stop` reports a `state` for what was captured (`measured`, `estimated`, `empty`, `invalid` or
  `notConverted`) and keeps every file it received. `analyze` gives the same `state`, a `timingSource`
  (`timeDeltas`, `sampleExecutionTimes` or `hitCount`) and a `message`, and exits with code 1 for
  `empty` and `invalid`. The server's answer when no session ran, `{"kind":1}`, is `empty`. JSON that
  is no CPU profile is `invalid`. `analyze` reads the file (Chrome DevTools format) as the AL extension does. A Sampling
  profile (`kind` 1) gives node `samples[t]` the self time `timeDeltas[t]`, and a total of self plus its
  children. Other profiles take the time of a node from `sampleExecutionTimes` (inclusive, self is
  inclusive minus children), with 1 ms per hit as a fallback when timing data is absent, which gives the state `estimated`. Times are
  microseconds, confirmed by a Sampling capture on the CDX Sandbox (9010 bytes, 17 nodes, 4 samples).
  See also
  [analysis-and-insight](./analysis-and-insight.md) for mapping hotspots to source.
- **Snapshots (`snapshot/`):** the snapshot debugger zip reader, the session store that remembers a
  started session between commands, and `save_finished_snapshot`. The REST calls (attach, status,
  finish) are in `al-dap` (`bc_debug/snapshot_debugger.rs`).
  A `WebServiceClient` profile covers one request, and `profile stop` works after it has ended. On BC
  29.1 a request of 0.2 s gave an empty profile at the 50 ms interval, one of 2 s gave 25 samples.
- **Snapshot capture and replay:** an `attach` with `"snapshot": "capture"` records a snapshot
  instead of debugging, and a `launch` with `snapshotFileName` replays a zip. The CLI is
  `al-explorer snapshot start|status|finish|list|show` and the MCP tool is `al_snapshot`. See
  [snapshot-debugging](./snapshot-debugging.md). This is Business Central's snapshot debugger, not
  the `test-snapshot` feature in [native-test-runtime](./native-test-runtime.md).
  `request_mode.rs` decides between launch, attach, capture and replay. The Zed extension compiles
  the same file, and the schema states the same rules. A blank or non-string `snapshot`,
  `snapshotFileName` or `request`, `snapshot` on a launch, `snapshotFileName` on an attach, and both
  fields together are errors before any sign-in or compile.

## Zed integration

`src/dap.rs` builds the adapter command: default `--dap` (native), `--dap-legacy` for the Microsoft
proxy via `al.useOfficialDap`. Debug configs are authored with the bundled snippets and validated
against `debug_adapter_schemas/al.json`, which exposes the native adapter's consumed launch fields
(authentication, breakOnError/Next/RecordWrite, environmentType/Name, tenant,
server/serverInstance/port, launchBrowser, startupObjectType/Id, schemaUpdateMode,
dependencyPublishingOption, allowUnverifiedNative, and validateServerCertificate) and the snapshot fields (`snapshot`,
`userId`, `snapshotVerbosity`, `snapshotOutputPath`, `snapshotFileName`, `snapshotPort`,
`allowProduction`, see [snapshot-debugging](./snapshot-debugging.md)). Zed consumes the schema's optional
`build` field when a user explicitly supplies one. Generated launch scenarios leave it empty:
the adapter's launch request already compiles through the shared build service and selects the
manifest-derived artifact atomically, while attach intentionally performs no build.

## MCP debug control

`al_debug` maps directly to daemon method `debug`. The MCP server owns one `Workspace` for its
lifetime, and that workspace retains the `NativeDebugSession`, so separate `tools/call` requests are
one continuous debugging session rather than isolated commands.

| `cmd` | Relevant parameters | Result/effect |
| --- | --- | --- |
| `start` | `config?`, `accessToken?`, or inline BC connection fields | Connect using the named project debug configuration (or the first AL configuration) and retain the session. Callers can instead supply `tenant`/`environmentName` for BC online or `server`/`serverInstance` for on-prem, plus authentication. The session waits for the next Web client session, so `breakOnNext` and `sessionId` are refused. A project configuration is refused when it has `request` `attach`, `snapshot`, `snapshotFileName`, a `sessionId` or a `breakOnNext` other than `WebClient`. The error names the request to send through the debug adapter, and the retained session stays. |
| `breakpoint` | `file`, `line`, `condition?`, `objectType?`, `objectId?` | Replace the breakpoints for that file and return BC verification details. Object metadata is normally resolved from the workspace index. |
| `state` | | Return running/paused status, current location, variables, session ID, and thread ID. Calling it also drains pending BC break events. `warnings` lists, once, each queued breakpoint Business Central did not arm when the session bound, with its reason. After a fatal debugger error from Business Central, this and every other command return that error until `stop`. |
| `stack` | | Return the complete BC call-stack payload for the current stop, enriched with a zero-based `frameId` for follow-up inspection. `StatementSpan` lines are Business Central's zero-based lines inside the object. `fileLine` is the one-based line in the AL file that `state` shows. |
| `variables` | `frameId?` | Return parsed locals for a stack frame (frame 0 by default). |
| `globals` | `frameId?` | Return parsed globals for a stack frame. |
| `expand` | `path`, `frameId?` | Expand a structured variable path in a stack frame. |
| `eval` | `expr`, `frameId?` | Evaluate an AL watch expression in the selected paused frame. |
| `continue` | | Resume execution. |
| `step` | `stepType: over\|in\|out` | Resume with the selected BC step mode. |
| `history` | `var?` | Return the bounded breakpoint-hit history, optionally filtered by variable name. |
| `stop` | `forget?` | Stop and terminate the BC debug session and clear it from the MCP workspace. With `forget`, send one `StopDebugging`, wait at most 2 seconds and remove the session whatever Business Central answers. |

Every follow-up `debug` command on a cloud session (`breakpoint`, `state`, `stack`, `variables`, `globals`, `expand`, `eval`, `continue`, `step`, `stop`) needs `--tenant` as `start` does. MCP callers pass `cliTenant` and `cliPurpose`. On a customer tenant the `--purpose` typed with `start` is kept for the session, so a follow-up needs `--purpose` only to name another issue. A refusal names the session's tenant. `start` is refused the same way while a cloud session on another tenant is open, and nothing is sent to either tenant. End that session first with `debug stop` and the session's own `--tenant`. When Business Central refuses `StopDebugging` or does not answer, the session is kept and `debug stop` can be run again. `debug stop --forget` removes it without waiting more than 2 seconds for Business Central. It needs no `--tenant`: when the tenant check refuses, the session is removed and nothing is sent. When the connection to Business Central is closed, the session is removed. A daemon that shuts down with a session open sends `StopDebugging` without the tenant check, as the session passed it at `start`, and waits at most 2 seconds. `history` reads the hits kept on this machine and needs no `--tenant`.

A typical client loop is `start` → `breakpoint` → poll `state` until paused → inspect `stack`
and `variables`/`globals` → `eval` and/or `step` → `continue` → `stop`. All results use MCP's normal
structured tool response and daemon errors are returned with `isError: true`, so clients do not need
to scrape terminal output.

For BC online and AAD targets, `accessToken` is optional. When it is absent, `al_debug start` uses the
same keyring-backed OAuth cache and refresh flow as `al-explorer authenticate login`. Clients do not
need to retrieve, print, or relay a bearer token. An explicit token remains available for headless
automation. `start` is launch-style and makes no `Attach` call. The adapter sends
`DebugAdapterConfigurationDone` once after BC reports `HubConnected` or `OnAttachedToConnection`. A rejection is
fatal for the session: `al_debug` reports it as an error on every later command.

A `breakpoint` command before the browser session opened from `browserUrl` has connected returns
`verified: false` with the message "queued: BC accepts breakpoints only after a web client session
binds to this debug session". The breakpoint is sent when BC reports the bind, before
`DebugAdapterConfigurationDone`, and `state` then reports hits on it. BC runs the bound session's code
without waiting for `DebugAdapterConfigurationDone`, so the daemon checks for the bind every 100 ms
after `start` instead of waiting for the next command.

This is a structured MCP control plane, not a second wire-level DAP endpoint. Zed's `launch`
request owns the compile-and-publish convenience flow. `al_debug start` connects to the configured
BC debug service. A client can call `al_build` to produce a fresh artifact, but publishing that
artifact is not part of `al_debug start` today. The target app must already be published, and the BC
runtime must be available and authenticated. Connection details can come from `.zed/debug.json`,
`.vscode/launch.json`, or the inline `al_debug start` arguments.

## Microsoft comparison

| Aspect | This project | Microsoft AL debugger |
| --- | --- | --- |
| Transport | native Rust DAP over stdio | external C# `EditorServices.Host` |
| Compile for launch | `alc` when the toolchain is found, else the native compiler with `allowUnverifiedNative` | `alc` + C# bridge |
| BC connection | direct SignalR + REST | EditorServices proxy |
| Conditional breakpoints | ✅ | ✅ |
| Pause-while-running | ❌ (BC limitation) | ❌ (BC limitation) |
| Timeouts | per-operation | blanket |
| Error bodies | capped + redacted | unbounded |
| Fallback | `al.useOfficialDap` keeps the Microsoft proxy, but it cannot start the Host on Linux without a wrapper | n/a |

## Design rationale

The native DAP server gives Zed launch/attach support, reuses the native emitter, and allows the BC
protocol handling to enforce
(per-operation timeouts, secret redaction, back-pressure-safe break events) in ways a black-box proxy
can't. AL still *executes* on the BC runtime. The adapter controls and inspects that runtime and does
not reimplement it.

The adapter sends `initialized` after `launch` or `attach`, not after `initialize`: a live session
sends it when Business Central reports the debugger attached, a snapshot replay sends it after the
launch response. A client sends `launch` or `attach` right after the `initialize` response.
`crates/al-test-harness/tests/dap_sequencing.rs` checks that order against a replay and against
scripted adapters, without Business Central.

The service-backed contract is `make live-bc-contracts`. It publishes the fixture, then drives the real
DAP framing and BC service through attach with `breakOnNext` set to `WebServiceClient`, breakpoint
verification, stack/scopes/locals, evaluation, step, continue, and disconnect. The request that
binds and stops is a GET on the fixture's API page. The profile requires explicit AAD
configuration, test identity, BC version, and bearer token. The default
repository fixture supplies the test/breakpoint details from tenant and
environment inputs. Missing external inputs exit as `UNAVAILABLE`, never passed.

## How to use

- **In Zed:** create a debug config from the snippets, then launch/attach from the debugger UI.
- **From an MCP client:** connect to **AL Tools**, then call `al_debug` with `cmd: "start"` and continue
  with `breakpoint`, `state`, `stack`, `variables`/`globals`/`expand`, `eval`, `continue`/`step`, and
  `stop` calls in the same MCP process.
- **CLI:** `al-explorer debug start|breakpoint|state|eval|continue|step|history|stop`.
  `al-explorer profile start|status|stop|analyze`. `al-explorer snapshot start|status|finish|list|show`
  ([snapshot-debugging](./snapshot-debugging.md)). `al-explorer init-debug` to scaffold `.zed/debug.json`.

## Limitations

- No pause, function breakpoints, set-variable, completions, restart, or step-back. Each request is
  rejected with a specific explanation, and every corresponding optional DAP capability remains false.
- Nested DAP variables use bounded adapter-owned `variablesReference` handles and lazy
  `ExpandNode` requests. MCP clients can also expand values explicitly by `path`.
- MCP exposes structured equivalents of the native runtime control and inspection loop rather than
  raw DAP request/event frames.
- `sessionId`, `breakOnNext` and `userId` are forwarded to the BC `Attach` payload (`userId` as the
  string `AttachOptions.UserId`). An attach also sends `userid` and `sessionId` on the hub URL (see above). `Agent` is sent as
  `ClientService` (3): `BreakOnNext.cs` has the values 0 to 3 and Microsoft's VS Code client maps
  `Agent` to `ClientService` too. Fields with no native
  behavior (`useMcpServerForDebugging`, `mcpServicePort`,
  `useVsCodeAuthentication`, `primaryTenantDomain`, profiling config) were **removed** from
  `debug_adapter_schemas/al.json`. The snapshot fields are back, because the native adapter now
  consumes them.
  When a launch config omits `breakOnNext`, attach defaults to `WebServiceClient`, the
  schema's documented default.
- Breakpoints and source display work only for files in the project folder. A breakpoint in dependency
  code (BaseApp, other apps) is reported `verified:false`, and frames in dependency code have no
  source because the `source` request is not served. The adapter calls `AddBreakpoint` only and never
  `AddBreakpointByName`.
- `evaluate` sends the expression to BC unchanged. Microsoft rewrites array element access (`arr[2]`
  becomes `arr."[2]"`) and passes `AllowLargeStrings` for the debug console. Neither is done here, so
  array element watches and strings over the normal limit may fail. The adapter calls `GetWatchNode` once, and passes the `WatchOption` argument from debugger major version 4.
- Microsoft launch keys that are not in the native schema are dropped without a warning:
  `forceUpgrade`, `useSystemSessionForDeployment`, `applicationFamily`, `usePublicURLFromServer`,
  `sandboxName`, `disableHttpRequestTimeout`, `vsCodeAuthenticationProvider`. Publish never sends
  `ForceUpgrade` or `UseSystemSession`. `authentication` accepts only `MicrosoftEntraID` and `AAD`.
- The `launchBrowser` URL differs from Microsoft's in three details. On-prem URLs lack `tenant=`. An
  object key is always sent, defaulting to Page 22, where Microsoft sends one only when
  `startupObjectId` is set. `applicationFamily` and a non-default `PublishEnvironment` suffix are not
  supported. A launch on the CDX Sandbox (BC 29, 2026-11-27) bound the browser session through this URL,
  verified a breakpoint and stopped on it.
- `--dap-legacy` (`al.useOfficialDap`) cannot start the Microsoft host on Linux with the AL 18.1
  extension. The adapter runs a file named `Microsoft.Dynamics.Nav.EditorServices.Host` directly, and
  that extension ships only `Microsoft.Dynamics.Nav.EditorServices.Host.dll` and `.exe` in `bin/`, with
  no `bin/linux/` apphost. Without `AL_EDITOR_SERVICES_PATH` it exits 1 with "EditorServices.Host not
  found". A `.dll` path fails with "Permission denied". It starts only when `AL_EDITOR_SERVICES_PATH`
  points to a wrapper script that runs `dotnet .../Microsoft.Dynamics.Nav.EditorServices.Host.dll "$@"`.
