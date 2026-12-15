# Snapshot debugging

Snapshot debugging records what a Business Central session does at the lines you choose (snappoints)
while the session runs, then lets you read the call stack and variables afterwards. It needs no
stopped session and no paused user, so it suits a Production-like error that is hard to reproduce
while you watch. This page covers Business Central's snapshot debugger. The `test-snapshot` commands and the
`al_testsnapshot` tools are a separate feature, described in [native-test-runtime](./native-test-runtime.md). Their
`validate` and `diff` work offline. Live capture and replay are not available yet.

Code: `crates/al-dap/src/dap/bc_debug/snapshot_debugger.rs` (REST calls),
`snapshot_capture.rs` (the steps the daemon and Zed share), `native_dap/capture.rs` (capture in Zed),
`native_dap/replay/` (replay in Zed), `crates/al-lsp/src/server/daemon/snapshot_dispatch.rs` (daemon
method `snapshot`), and the fields in `debug_adapter_schemas/al.json`.

## Capture in Zed

Add an `attach` scenario with `"snapshot": "capture"` to `.zed/debug.json`:

```json
[
  {
    "adapter": "al",
    "label": "Snapshot the next web client session",
    "request": "attach",
    "environmentType": "Sandbox",
    "environmentName": "Sandbox",
    "tenant": "00000000-0000-0000-0000-000000000000",
    "snapshot": "capture",
    "breakOnNext": "WebClient",
    "userId": "user@contoso.com",
    "snapshotVerbosity": "SnapPoint",
    "snapshotOutputPath": ".snapshots"
  }
]
```

Set Zed breakpoints in AL files, then start the scenario. Each breakpoint becomes a snappoint and a
breakpoint condition becomes the snappoint condition. The capture arms when Zed sends
`configurationDone`, so the breakpoints are fixed from then on. Disconnect and attach again to change
them.

| Field | Meaning |
| --- | --- |
| `snapshot` | `capture` turns the attach into a recording. |
| `breakOnNext` | Required. The kind of session to record next: `WebClient`, `WebServiceClient`, `Background` or `ClientService`. `Agent` cannot be recorded. |
| `userId` | Record only this user's session. A user security ID (GUID) or a user name. Without it, the next session of any user on the tenant is recorded. A name is looked up through the Automation API, which works on SaaS only. |
| `sessionId` | Record the server session with this id instead of the next one. |
| `snapshotVerbosity` | `SnapPoint` (default) records variables at the snappoints and where an exception is held. `Full` also records every call. |
| `snapshotOutputPath` | Folder for the saved zip inside the project. Default `.snapshots`. A relative path is relative to the project root. |
| `snapshotPort` | On-premises only. The port of the snapshot debugger services, default 7083. |
| `allowProduction` | Allow a Production environment. Without it a Production target is refused before any sign-in. The check reads the configuration's `environmentType` and `environmentName` and does not ask the server for the environment's type. |

Snappoints are optional. With none, the default `SnapPoint` verbosity still records a method context
that holds an exception.

Only the first web client session after the capture is armed is recorded. A browser reload or a new
tab starts a new session, which is not recorded.

`Full` verbosity records every method context. Opening one sales order recorded 1.47 MB with `Full`
and 30 KB with `SnapPoint`, so use `Full` only when you need the whole call path.

### What you see

The capture only records, so Zed shows no stack, no variables and no stepping. Progress arrives as
Output events:

- A line with the debugging context (a GUID) and the attach kind when the capture is armed.
- `Snapshot status: <status>` each time the server status changes (for example `Started`).
- A warning when the session has been `Started` for 8 minutes. The server drops a started session
  after 10 minutes, so finish it before then.
- A warning when the BaseApp version of the environment differs from the version the snappoints were
  set against (see below).

Disconnect to finish. The adapter downloads the snapshot, saves the zip under `snapshotOutputPath`
and prints `Snapshot saved to <path>`. The adapter saves the scenario `label` in the session record, so `al-explorer snapshot status` and `finish` find the configuration of a Zed capture by that label. When the label is no longer in the configuration file, the configuration with the same tenant, environment, server and snapshot port is used when exactly one matches. If the finish fails before the server has finished the capture, the session record stays on this machine and `al-explorer snapshot finish` retries it. After the server has finished, a second finish returns nothing, and the message says so.

Before it asks the server to finish, `finish` creates a staging file `.<context>.zip.partial` in the store dir (`<local data dir>/al-lsp/snapshot-sessions`, context in lower case), and it does not finish when that fails. The zip is then written to these places, in order:

1. The staging file in the store dir.
2. The output folder. On success the staging file is removed.
3. When the output folder fails, the staging file is renamed to `<store dir>/<context>.zip`.
4. When the staging write failed as well (for example a full disk that holds both the store and the project), a private folder on the runtime filesystem: `$XDG_RUNTIME_DIR/al-lsp/snapshot-recovery`, or a new `al-lsp-snapshot-<pid>-<n>` folder under the temp dir when there is no runtime dir.

If a staging file from an earlier finish already holds a complete zip, finish moves it to `<store dir>/<context>.zip`, stops without asking the server, and names that path.

The message names the path where the zip was kept. The zip is lost only when the store, the output folder and the recovery folder all cannot be written. The message then names the three places and gives the byte count. When the adapter creates the output folder it also writes
a `.gitignore` with `*` into it. An existing folder is left alone. `al-explorer snapshot finish` does the same from a
terminal.

## Replay in Zed

Replay is a `launch` with `snapshotFileName`:

```json
[
  {
    "adapter": "al",
    "label": "Replay a snapshot",
    "request": "launch",
    "snapshotFileName": ".snapshots/3033906a-fe68-4bee-85e3-bbb2ebc91e1b.zip"
  }
]
```

A relative path is relative to the project root. The entry can sit in the same `debug.json` as the
server configurations. It names no server, so the CLI and the language server skip it when they
look for one. Nothing is compiled or published and no token is read, so replay works offline. The adapter reads the zip and walks the recorded statements with the
stepping rules of Microsoft's debug adapter. It supports continue, next, stepIn, stepOut and
breakpoints (continue runs to the next snappoint or breakpoint). Variables exist only at snappoints
and at a context that holds an error. An error stop has reason `exception`, and the error message is
the value of the last Locals entry, `_ALException`, as in Microsoft's host. A capture with no
snappoints that hit an AL error replayed this way on the live Sandbox, the same as in Microsoft's
host, and the call stack showed the trigger chain.

Each frame opens the first source that exists, in the order Microsoft's host uses: the workspace
file when the workspace declares the object, then the source stored in the zip (written read-only to
the `snapshot-sources` cache folder), then the source of a dependency package, the
same file that go to definition opens. The packages come from the folders the compile step of the
adapter uses: the packages folder (`.alpackages` by default, or `al.packageCachePath`) and
`appLocalFolderPaths`. A generated outline is not used. An object with none of
these gets a frame without source and one `output` line. When the workspace file differs from the
zip's source of the same object, one `output` warning says line numbers can be off. A file that
cannot be made read-only is reported in one `output` line. Differences from Microsoft's adapter: the
`stopped` reason is the DAP value `step`, the `initialized` event follows the `launch` response, no extra `stopped`
follows `terminated`, and `output` text carries no timestamps.

## Live test results

Tested on a BC 29.0 Sandbox:

- A web client capture with Base Application snappoints (page 42 Sales Order) recorded the stops.
  Replaying it matched Microsoft's AL host for continue, next, stepIn and breakpoints.
- A Zed capture with breakpoints in the project's own files recorded 6 stops, in a page extension
  and a codeunit, with variables at each stop.
- A capture with no snappoints recorded an AL error, and replay showed it as described above.

Tested on a BC 29.1.57326.59368 Sandbox:

- A `WebServiceClient` capture finished 5 seconds after the status became `Started` recorded 3 stops,
  and the request answered 200. See [Web service requests](#web-service-requests).

With `--dap-legacy` (the setting `al.useOfficialDap`) a `launch` with `snapshotFileName` goes to
Microsoft's `EditorServices.Host`, which replays it. The proxy does not compile, publish or edit that
request.

## Snappoints in Base Application code

A snappoint is an object type, an object id, a line and an optional condition. In Zed, set the
breakpoint in a file and the adapter finds the object around the line. For code you do not own, open
the object with go to definition. Zed shows the package source from the virtual source cache, and
breakpoints in that file become snappoints in the real object. A symbol outline (built from symbols
when the package ships no source) has no real line numbers, so a breakpoint in it is refused.

From the CLI or MCP, give the object form `<type>:<id or name>:<line>[?condition]`, for example
`page:42:2530` or `page:"Sales Order":2530`, or a file form `<file>:<line>[?condition]`. Types are
table, report, codeunit, xmlport, page, query, pageextension, tableextension and reportextension.
Lines are 1-based. Quote a name with double quotes when it has a space, a colon, a `/`, a `\`, a `?`, a `"` or an `.al` ending. Write each `"` inside the quotes as `""`, for example `table:"G/L Account":42` or `table:"My ""X"" Table":3`. A quoted name is read as a name whatever it holds. It is looked up in the
workspace and its packages, and a name that matches no object or several objects is refused with the
ids it found.

The two forms count lines differently. In the file form the line is the file's line, as the editor
shows it. In the object form the line is counted in the object's own unit, which is the line
`snapshot show` and the snapshot's source print for that object. In a file with one object the two
are the same. In a file with several objects, an object's unit starts on the line after the previous
object closes, with the file's `using` and `namespace` lines in front.

Line numbers must match the code the server runs. The adapter compares the BaseApp version of the
environment (read through the Automation API) with the package the snappoint came from and with the
BaseApp in `.alpackages`, and warns when they differ.

## Command line

All commands run through the daemon and use a launch configuration from `.zed/debug.json` or
`.vscode/launch.json` for the server, tenant and sign-in. `--config` names it and is optional on `start` (the first configuration is used when it is left out).

```sh
# start: snappoints on page 42 for the next web client session of one user
al-explorer --tenant <GUID> snapshot start --config "Sandbox" --break-on-next WebClient \
  --user user@contoso.com --snap page:42:2530 --snap page:42:2531

# status: the newest unfinished session of this project, or --context <guid>
al-explorer --tenant <GUID> snapshot status

# finish: download and save the zip, default folder .snapshots
al-explorer --tenant <GUID> snapshot finish --out .snapshots

# list: sessions started from this machine
al-explorer snapshot list

# show: stops of a zip with stack and variables
al-explorer snapshot show .snapshots/3033906a-fe68-4bee-85e3-bbb2ebc91e1b.zip --stop 1 --fields "No.,Description"
```

A customer tenant also needs `--purpose <TEXT>`. A refusal by the tenant guard exits with code 3.

`start` requires `--break-on-next` and takes `--config` (default: the first configuration), `--snap` (repeatable, optional),
`--user`, `--session-id`, `--verbosity snappoint|full` (default `snappoint`) and `--allow-production`.
`status` and `finish` take `--context` and `--allow-production` (required for a Production environment), `finish` also `--out` (a folder inside the project, relative or absolute), `--wait-started` and `--after`. `show` takes `--vars`, `--fields`,
`--stop` and `--json`. `--vars` applies to the text and the JSON output. `--fields` shapes the text output only, because JSON carries the whole record. The session record is kept on this machine, so `status` and `finish` use the newest unfinished session started in this project when `--context` is left out.

## Web service requests

Business Central drops the context of a `WebServiceClient` capture when the captured request ends.
After that `status` and `finish` answer 404 and the capture is lost, so the finish has to arrive
while the request runs:

1. Arm the capture: `snapshot start --break-on-next WebServiceClient --snap <spec>`.
2. Run `snapshot finish --wait-started 60 --after 5`. It reads the status twice a second, waits for
   `Started` for up to 60 seconds, records for 5 more seconds and then finishes.
3. Send the request from another terminal while the command waits.

`--wait-started` takes 1 to 1800 seconds. `--after` takes 0 to 540 and defaults to 5. When no session
starts in time, no finish is sent and the capture stays armed. The JSON result holds the status that
ended the wait as `statusBeforeFinish`.

Choose `--after` by the number of stops you need. Each stop costs about 2 seconds, so a request that
normally takes 0.3 seconds took 12.8 seconds with a snappoint that it passes 8
times. Measured on BC 29.1 for that request:

| Finish sent after | Stops in the zip | Answer to the request |
| --- | --- | --- |
| 1 s | 0 | 500 |
| 3 s | 1 | 200 |
| 6 s | 2 | 200 |
| 10 s | 5 | 200 |
| after the request ended | none, the finish answers 404 | 200 |

A finish that is too early cuts stops or makes the request fail. One that is too late loses the
capture. Add snappoints only where you need them, and use `WebClient` when the same code also runs
from a page: that capture lasts until you finish it.

A request is sometimes not bound: it ends at normal speed and the status stays `Initialized`. This
happened to the first request in 4 of 6 full live contract runs and in none of 11 captures outside
it. Three of the four runs repeated the request, and the fourth or sixth was captured. The cause is
not known. Repeat the request until the finish command ends.

## MCP

The `al_snapshot` tool takes `action` (`start`, `status`, `finish`, `list`, `show`) and the same
parameters under camelCase names: `config`, `snaps`, `breakOnNext`, `userId`, `sessionId`,
`verbosity`, `allowProduction`, `accessToken`, `context`, `outputDir`, `waitStartedSeconds`,
`finishAfterSeconds`, `path`, `vars`, `fields`, `stop`
and `json`. `breakOnNext` is required for `start`. A cloud `al_snapshot` call needs the declaration fields `cliTenant` (the tenant GUID) and `cliPurpose` (customer tenants only). See [mcp-tools](../reference/mcp-tools.md).

## Limits

- The server drops a debugging context that no session attached to within 30 minutes, and a started
  session 10 minutes after it started. The error "the server no longer knows this debugging context"
  means one of these happened, the captured web service request ended, or the session was finished
  elsewhere. The local session is then retired, with the status `Gone`: `status` and `finish` without
  `--context` no longer select it. After any other error the session stays selectable and a retry works.
- The server drops a `WebServiceClient` capture when the captured request ends, see
  [Web service requests](#web-service-requests). `WebClient` captures end when you finish them.
- The adapter in Zed finishes on disconnect only. For a web service request use the CLI or MCP.
- A per-tenant extension is recorded only when its `app.json` has
  `"resourceExposurePolicy": { "allowDebugging": true }`. Microsoft's default is false, and without
  it the extension's code is not recorded.
- Only the first web client session after arming is recorded, see Capture in Zed.
- Production is refused unless `allowProduction` is set, before any sign-in. The check reads the configuration's `environmentType` and `environmentName` and does not ask the server for the environment's type.
- A snapshot zip holds customer data. Keep it out of git. The adapter writes a `.gitignore` into a
  folder it creates. Replay writes the zip's sources to `<cache>/al-lsp/snapshot-sources` (the user cache folder), mode 0700, and falls back to the system temp folder only when there is no user cache folder.
- Capture is authorised like any other attach, so a refused target fails in the debug console. A
  replay launch reads a local zip, sends no credential and skips that check, as Microsoft's adapter
  does. The package folders it reads for sources pass the same project trust check as the compile
  step.
