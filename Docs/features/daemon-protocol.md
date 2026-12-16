# Daemon Protocol

**Modules:** `crates/al-lsp/src/server/daemon/` + `crates/al-protocol/`. **Status:** ✅ shipped
(Linux, macOS, and Windows)

`al-lsp daemon --project <path>` is the shared backend whose dispatcher the CLI, contributor tasks,
and the MCP bridge use. Daemon mode serves JSON-RPC 2.0 over a Unix-domain socket on Linux/macOS and
a named pipe on Windows. MCP mode calls the same dispatcher in-process over stdio. The editor's LSP
path uses LSP handlers directly and does not go through the daemon. See
[architecture](../architecture.md).

## Transport (`al-protocol/`)

- **Wire format:** newline-delimited JSON-RPC 2.0 (`Request { jsonrpc, id, method, params? }`,
  `Response { jsonrpc, id, result? , error? }`, `RpcError { code, message }`). Standard error codes
  plus `-32000` (code analysis), `-32001` (file not found) and `-32002` (a path outside the loaded
  project).
- **Request ids:** string, number, and `null` ids are all accepted per the spec, and the response
  echoes the id exactly as received. A message with **no** `id` is a notification: it is dispatched
  but not answered. Text that is not valid JSON returns `-32700` (parse error) with a `null` id.
  Valid JSON that is not a valid request object returns `-32600` (invalid request), echoing the id
  when one is present.
- **Endpoint name (`socket.rs`):** an FNV-1a hash of the canonicalized project root, so a project
  always gets the same name. Linux uses `$XDG_RUNTIME_DIR/al-lsp/{hash}.sock` with a
  `/run/user/{uid}` fallback. macOS uses its
  per-user `$TMPDIR` when XDG is unset. Windows uses
  `\\.\pipe\al-lsp-{user-scope-hash}-{project-hash}`. Unix directories are `0700` and sockets `0600`.
- **Auto-start and locking (`client/mod.rs`):** `DaemonClient::connect` tries the local endpoint,
  else takes a per-project filesystem `.lock` (atomic `create_new`) and spawns the daemon while
  other clients wait. Stale locks (>30 s) are reclaimed. Client timeouts: 2 s socket poll (not the request deadline), 30 s default
  request timeout, 60 s init wait with 250 ms retries while the daemon reports "initializing".
  When a request deadline expires the client remembers that id and drains the daemon's late answer
  before reading the next response, so one slow request does not skew the connection.
- **Build identity (`identity.rs`, `handshake`):** a daemon outlives the command that started it, so
  `connect` asks every daemon it reaches, one it just started included, which build it came from
  and compares that with its own.
  A mismatch, or a daemon too old to answer `handshake`, is asked to shut down. The client waits for
  the endpoint to stop accepting, starts the `al-lsp` beside its own executable, and retries
  once. `AL_ALLOW_MISMATCHED_DAEMON` keeps the running daemon instead.
  The "built from other code" notice comes from `notify()` in `al-protocol` (not from `al-lsp --extension-build`). CLI
  commands print it to stderr. The al-explorer TUI installs a notice sink (`set_notice_sink`) before it enters the alternate
  screen, so the notice shows in the objects pane instead and stderr stays untouched. The identity is the
  `al-lsp` version plus the git commit with a dirty marker, and a hash of the `al-lsp` executable's
  size and mtime when the tree is dirty or is not a git checkout. A rebuild of uncommitted work
  does not change the commit, and the executable hash catches that case. `connect_existing` checks
  the proof described below and does not replace the daemon, so lifecycle tooling can reach a
  daemon of any build.

  The identity says which build answered. It says nothing about who runs the process and must
  not be used as an access control. What decides whether a daemon may be talked to is the
  endpoint check in `endpoint.rs`, which walks the socket directory's owners, refuses an endpoint
  that is a symlink or not a socket, and compares the peer's uid (`SO_PEERCRED`, `getpeereid`)
  with this user's before a byte is sent.

  Within that, the answer is still bound to a process that can read this user's runtime
  directory. The client sends a nonce. The daemon answers with an HMAC-SHA256 over the nonce
  and the identity, keyed by `handshake.key` in that directory (32 random bytes, mode 0600,
  created with `create_new` by whichever side looks first). The client verifies it. Without
  that, every input to the identity is world-readable (the commit is in the binary and the
  file tag hashes a length and an mtime anyone can `stat`), and a one-line answer would pass as
  a matching build.

  The proof is checked before the identity, and a failure is not a build mismatch. A proof
  that does not verify is refused with its own error, `AL_ALLOW_MISMATCHED_DAEMON` does not
  reach it, and the endpoint is sent nothing after the handshake, so a process squatting on
  it does not receive the `shutdown` that would let it race the replacement. A replacement
  started from this binary must prove itself too, and one that does not is refused rather than
  used. A client that cannot name its own build still checks the proof. A daemon that
  answers with no proof at all predates the proof: on Unix, where the kernel peer check has already
  said the process is this user's, it is replaced as a mismatch. On Windows the proof is the
  only check of who owns the pipe, so a missing proof, or no key or nonce to make the
  challenge with, is refused, and an old daemon there is stopped by hand.
- **Binary resolution (`find_al_lsp_binary`):** the `al-lsp` beside the running executable wins. A
  fallback to PATH is logged at warn level with the path and version, and refused when that version
  differs from the client's, with an error naming both and how to install a matching pair.
  `AL_ALLOW_MISMATCHED_DAEMON` allows it. `al-lsp --version` prints `al-lsp <version> (<build>)`,
  which is what the client runs for the check.
- **Lifecycle (`daemon/mod.rs`):** ≤64 concurrent connections (semaphore). A connection over the
  limit receives a JSON-RPC "server busy" error frame before the socket is closed. Shutdown waits
  up to 10 s for in-flight connections to finish. 64 MB max request line. A lifecycle task polls
  once a second and stops the daemon in two cases:
  - **Idle:** 30 minutes by default, measured from the *start* as well as the end of each request and
    suspended while any request is in flight, so a long build, download or live-BC capture is
    not stopped partway (it is also skipped while a debug session is active). Both skips
    are logged at warn with the in-flight count, because past the idle window they are the two
    reasons a daemon outlives the session that started it. `--idle-timeout-secs` or
    `AL_DAEMON_IDLE_SECS` change the window, and `0` keeps a daemon that an editor session owns.
  - **Project root gone:** the daemon stops once its project directory has been missing for two
    consecutive polls, whatever the idle window and whatever is in flight. Nothing can use such a
    daemon, and deleted git worktrees left the most daemons running. The second poll keeps a
    momentary filesystem failure from stopping a live daemon.
- **Memory:** `status` reports `memory.residentBytes` and `memory.peakResidentBytes`, and
  `diag` with `{"cmd":"summary"}` the same pair under `process`. These are what the operating system sees, which is
  the number that decides whether a daemon is worth restarting. The per-structure totals beside
  them count only allocations the workspace owns. Current resident size comes from `/proc/self/status`
  on Linux and is null elsewhere. The peak comes from `getrusage` on every Unix.
- **Startup and refresh:** a workspace `.al` file that cannot be read, is neither UTF-8 nor UTF-16
  with a byte order mark, or is over 50 MiB is left out of the index, and the other files are
  indexed. A file the document store rejects (over `maxDocumentSizeBytes`, or without a
  file URI) is skipped the same way. Daemon and MCP startup continue, and a skipped file is read
  again on the next request. A file that changes while it is read is read again, and after a few
  tries keeps its previous indexed text until the next request.
- **Incomplete index:** while a source file is left out, or the project could not be scanned (more
  than 10,000 `.al` files, more than the total size limit, a folder that cannot be listed), every
  response whose result depends on the index carries a top-level `warnings` array next to `result`
  that names the files and the reason. `al-explorer` prints it to stderr, MCP puts it in
  `diagnostics`, and the editor shows one message per change of the missing files. `freeIds`, and
  `generate` without an `id`, refuse, because the missing file can hold the ID. The file and size
  limits are fixed: open the folder of one app, or move AL files that are not part of the app
  into a folder whose name starts with a dot. The next request after the repair answers without
  the warning. The other responses have no `warnings` field.
- **Read limits:** a request reads each input file through one open that does not wait on a FIFO,
  checks that the handle is a regular file and stops one byte past its limit, so a file that grows
  while it is read is refused too. The error starts with the operation that refused it, such as
  `read snapshot:` or `read architecture rules:`. Limits: `app.json`, `AppSourceCop.json` and
  `.alarch.json` 1 MiB, a source file 50 MiB, a test snapshot 64 MiB, a profile 500 MiB, and the
  extension's `binary-checksums.txt` 1 MiB.
- **UTF-16 source:** the Microsoft compiler reads UTF-16 with a byte order mark, so such a file is
  decoded for the index, search and navigation. The commands that write source write UTF-8, so
  `format`, `fix`, `sortMembers`, code actions and a rename that would change the file are refused.
- **Changes on disk:** before each request other than `handshake`, `ping` and `shutdown` the
  daemon reads what changed in the project since the last one. A metadata walk reads each `.al` file that is new or whose size or mtime moved,
  and drops deleted ones. Overlapping requests can share the walk when it started after all of
  them arrived and the project root and published generation still match. A request that arrives
  during a walk needs another one because the first may have passed a file that just changed.
  `app.json`, `.zed/debug.json` and `.vscode/launch.json` are hashed by
  content and read into the project again when the hash changed, so an edit to `application` or a
  dependency reaches the next `deps` or `download-symbols`. A manifest that no longer parses
  leaves the one read before in use, with a warning in the log. The settings files and the other
  trust inputs are stamped by size and mtime, and when a stamp moves the daemon reads the settings
  into its configuration again and decides trust again (see [project trust](project-trust.md)).
  The symbol package folders (`al.packageCachePath`, default `.alpackages`, and each
  `al.appLocalFolderPaths` entry) are stamped by the name, size and mtime of each `.app` file in
  them and by whether trust lets the daemon read each folder. When the stamp moves, because a
  package was copied in, removed or rewritten, because a changed setting names other folders, or
  because trust now allows or refuses a folder that a link carries outside the project, the daemon
  lists the folders again and loads their packages into a new symbol index before it answers.
- **Requests on one connection:** the daemon runs each request on a connection as its own task, up
  to 8 at once, and writes each response when its request finishes, so a `ping` sent behind a long
  `tests.run` on the same connection is answered first. A client matches responses to requests by
  `id`. While 8 requests are running, the daemon reads one more request from that connection and
  holds it until one finishes, and reads nothing after it. The shipped client (`DaemonClient`) sends one request and waits for its response, so a
  caller that wants two requests running at once through it opens a second connection. Up to 64
  connections are served at once. There is no per-request cancel message. A client that times
  out but keeps the socket open can still receive a late reply. Once the daemon sees the socket
  close, it cancels the bounded commands below.
- **Files changed on disk:** `format`, `fix`, `fix.applicationArea`, `fix.tooltips`,
  `fix.dataClassification` and `sortMembers` compare the file on disk with the text they read
  before they write. When the file changed, they write nothing and answer an error that names the
  file and says to run the command again. The command fails with that error, and the user or
  agent runs it again, which reads the new text.

## Command deadlines

The daemon starts these clocks when it accepts a decoded request, before waiting for a free
slot. MCP starts them at dispatch. Expiry returns `REQUEST_CANCELLED` (-32800). A client that
stops waiting sooner can close the connection to cancel its bounded commands.

| Command | Individual limit | Total command limit |
|---|---|---|
| `downloadSymbols` | 5 minutes per HTTP attempt, at most 30 seconds per retry delay | 10 minutes across dependencies, feeds, retries and indexing |
| `compile`, `package` | `AL_COMPILE_TIMEOUT_SECS` controls one compiler process, default 600 seconds. Zero or less removes the process limit | 10 minutes even if the process limit is longer or disabled |
| `tests.run`, `tests.run_batch`, `tests.run_auto` | `timeoutMs` per test, default 30 seconds locally and 120 seconds live. A live debugger suspends this per-test limit. `liveTimeoutMs` covers the live run, default 30 minutes | 1 hour including setup and reports |
| `tests.snapshot_capture`, `tests.snapshot_replay` | The test runs under the capture clock | `timeoutMs`, default 5 minutes, including setup, debugger calls, detach and output |

Cancellation drops pending network work, stops waiting for a compiler child and requests its
termination. A server may finish a method already running. A blocking filesystem operation or
native compiler step can finish after cancellation. Packages published before cancellation stay
on disk. A queued report or snapshot commit checks for cancellation before the first rename.
Once replacement starts the commit can finish, including the other files of a report set.

## Dispatch

`dispatch_request()` in `daemon/mod.rs` routes a method string to a handler. The handlers live in
focused submodules:

- `lsp_dispatch.rs`: the LSP-style queries (hover, definition, references, implementations,
  completions, signatureHelp, rename, documentSymbols, foldingRanges, semanticTokens, inlayHints,
  codeActions, search, object, byId, events, subscribers, composed, packages, deps).
  `rename` also answers `sourceDigests`, the SHA-256 of the text of each edited file by URI. A client
  that writes the edit compares them with the files first.
- `build_dispatch/`: build, analysis, codegen, fixes, ID allocation, symbol/auth, tests, and XLIFF
  (`mod.rs`, `build/`, `codegen.rs`, `fixes.rs`, `free_ids.rs`, `symbols_auth.rs`, `tests_dispatch/`,
  `xliff.rs`).
- `insight_dispatch.rs`: trace, traceChain, entrypoints, graphExport, insightStats, deadCode,
  nativeCheck, impact, tableImpact, suggestEvent, eventMap.
- `mod.rs` itself answers `diag`, `ping`, `status`, `handshake` and `shutdown`. The
  `dispatch_table!` list there declares, for every method, whether it reads or rewrites a path the
  caller names and whether it can spend a Business Central credential, and generates the dispatch
  match from that list. A path in a parameter of the method's own is `named` when the method only
  reads it and `named_write` when it creates or rewrites it, and a `named_write` path resolves under
  the project root only.
- `debug_dispatch.rs`: stateful `debug` session control (start, breakpoint, stack/variables/globals,
  expand/eval, continue/step, history, stop), used by both CLI and MCP `al_debug`.

The complete method list is in the [daemon method reference](../reference/daemon-methods.md).
Limits: a duplicate-detection `minTokens` or `minSimilarity` out of range is refused with an
invalid parameter error, a graph export over 50,000 nodes and edges answers an error that says how
to narrow it, and trace depth is bounded. JSON-RPC `null` results are serialized explicitly.
Workspace-scale walks (`deadCode`, `trace`, `traceChain`, `entrypoints`, `graphExport`,
`insightStats`, `impact`, `tableImpact`, `suggestEvent`, `eventMap`, `references`, `rename`,
`duplicates`, `audit.dataClassification`, `permissions.audit`) run on the blocking pool so
they do not stall the async worker driving every connection's I/O.

## One dispatcher, three front ends

The CLI, MCP, and contributor tasks all reach the daemon's dispatcher. `al-explorer` sends these
methods directly. MCP's `al_call` forwards any method and parameter object to the same dispatcher,
with named aliases for common agent workflows. Checkout-local `.zed` tasks shell out to
`al-explorer`. Each operation has one implementation and gives the same answer whoever asked. A
new dispatcher method is reachable from MCP through `al_call` with no second registration.

## Microsoft comparison

Microsoft's AL tooling has no public daemon or IPC interface. Analysis runs inside the VS Code
extension and the .NET language server. This daemon exposes the engine as a documented JSON-RPC
API that scripts, CI and AI tools can call.

## Design

A persistent daemon does the indexing and graph building once and reuses it for every later
request, so CLI and TUI requests after the first answer quickly. One dispatcher gives every front
end the same behavior and one place to enforce limits (concurrency, request size, idle shutdown)
and to add a method. MCP reaches a new method through `al_call` at once, and CLI commands and Zed
tasks can add their own arguments on top.

## How to use

`al-explorer` and MCP talk to the daemon for you. To run it yourself:

```
al-lsp daemon --project /path/to/project [--idle-timeout-secs 1800]
```

Then any `al-explorer <command>` in that project connects to it (auto-starting it if needed).

To stop one, `al-explorer daemon-shutdown` in the project directory. It returns only once the
endpoint has stopped accepting, so the next command cannot reach a dying daemon. The plugin runs it
from a `SessionEnd` hook.

## Platform verification

Cross-platform support is covered at three levels:

- `cargo test -p al-protocol` includes
  `client::cross_platform_tests::local_transport_round_trip_uses_real_platform_backend`. It binds
  the backend selected for the host, exchanges a framed JSON-RPC request and response, and therefore
  exercises a Unix-domain socket on Linux/macOS or a real named pipe on Windows.
- The native harness runs the compiled `al-lsp` and `al-explorer` binaries. Its `cli_smoke` and
  `extension_smoke` suites verify daemon auto-start plus a request/response round trip.
- `.github/workflows/ci.yml` runs both layers on `windows-latest`, after building both binaries.
  Cross-compiling shows that the Windows code builds but does not run the named-pipe code.
  Repository consistency tests pin those Windows CI commands, so the Windows coverage cannot be
  removed without a failing test.

See the [testing guide](../testing-guide.md#daemon-ipc-on-linux-macos-and-windows) for the exact
commands and platform matrix.

## Compatibility boundaries

- Local-only transport on every supported platform: Unix-domain sockets on Linux/macOS and named
  pipes on Windows.
- Build boundary: daemon `compile` and `package` are JSON-RPC transport aliases over the shared
  `al_compile` service and return the same normalized build envelope. LSP `al.compile` stays a
  direct handler because it must publish and clear editor diagnostics. It calls the same service
  and backend selection rather than forwarding through daemon IPC. Publish and native DAP use the
  artifact path that service returns, not the newest file in the output folder.
