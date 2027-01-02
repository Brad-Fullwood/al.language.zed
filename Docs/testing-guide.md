# Testing guide: how to verify each layer

A change is **not verified by `cargo build`**, and often not by unit tests
alone. Match the verification to the layer you touched, **run it**, and assert on
real output (or inspect the screenshot), not just an exit code.

| You changed… | Run this |
|---|---|
| Parser / symbols / semantic / formatting / lint / metrics in a single crate | `cargo test -p <crate>` |
| Anything crossing crates, or `al-lsp` LSP/daemon/MCP protocol behavior | crate unit tests **plus** the native harness: `cargo test -p al-test-harness` |
| Daemon endpoint, framing, connection, timeout, auto-start, or platform code | `cargo test -p al-protocol` plus `cargo test -p al-test-harness --test cli_smoke --test extension_smoke`. Named-pipe changes must also pass native Windows CI |
| `al-explorer` CLI / TUI | `cargo test -p al-test-harness --test cli_smoke --test tui_smoke` |
| tree-sitter grammar or generator | Grammar crate/generator tests, fixture build, and `tree-sitter-al/tests/run_repo_tests.sh` |
| `languages/al/*.scm`, `extension.toml`, language-server wiring, in-editor behavior | GUI e2e: `crates/al-test-harness/editor-e2e/drive.sh`, then **open the screenshot** |
| Native `.app` emit / `alc` / live semantic bridge | env-gated harness tests with `AL_TOOL_PATH=…` (see below) |
| Publish/install and native DAP | strict live service profile: `make live-bc-contracts` (see below). The order of a debug session without a tenant: `cargo test -p al-test-harness --test dap_sequencing` |
| Generated artifacts (`languages/al`, grammar, themes) | `make repro-artifacts` (and `scripts/check-release-hygiene.sh`) |
| Anything you intend to release | `make release-dryrun` |

## 1. Unit tests (per crate)

```bash
cargo test -p al-syntax          # one crate
cargo test --workspace --exclude zed-al   # whole engine (zed-al is a wasm-only cdylib)
```

`zed-al` is excluded from the native workspace command because its release
artifact targets `wasm32-wasip2` and must be a WebAssembly component. Run its host-side unit tests with
`cargo test -p zed-al`, then build the actual extension with `make wasm`. Unit
tests do not prove the behavior survives the real binary transport. That is what
the native harness covers.

Property tests (`proptest`) run inside the workspace suite at their default budget of 128 cases
(32 in `al-emit`). The nightly `Property tests (deep)` workflow
(`.github/workflows/property-nightly.yml`) runs them with `PROPTEST_CASES=8192` and uploads any
`*.proptest-regressions` file a failure writes. Commit that file, so every later run replays the
failing input first.

## 2. Native harness: the real binaries (`al-test-harness`)

`cargo test -p al-test-harness` drives the **compiled** `al-lsp` and
`al-explorer` binaries as subprocesses and asserts on their actual output. This
is the minimum bar for parser/symbol/semantic/format/lint/metric changes and any
`al-lsp` protocol change.

```bash
cargo build -p al-lsp -p al-explorer        # the harness drives these
cargo test  -p al-test-harness              # all default (non-env-gated) tests
```

The harness fails a run whose `al-lsp` or `al-explorer` binary is older than the sources of the
crates it links, because `cargo test -p al-test-harness` does not rebuild them and the run would
describe the previous build. Set `AL_HARNESS_ALLOW_STALE_BINARY=1` to run against an older binary
on purpose.

Representative tests under `crates/al-test-harness/tests/` (run one with
`--test <name>`):

- `cli_smoke`, `cli_analysis`: `al-explorer` JSON-RPC CLI surfaces. `cli_smoke` auto-starts the
  daemon and uses the host's real local IPC transport.
- `extension_smoke`: compiled binary resolution plus daemon auto-start/response and MCP startup.
  This is wiring coverage, not rendered-editor coverage.
- `tui_smoke`: drives `al-explorer` in a real PTY and renders the screen with a
  `vt100` parser (the Rust replacement for the former `tui.py`).
- `mcp_stdio`: the MCP server over stdio.
- `transport`: in-memory LSP `Content-Length` framing and malformed-message edge cases. It does not
  exercise daemon IPC.
- `e2e`, `integration_full`, `edit_lifecycle`, `cancellation`,
  `test_engine_e2e`, `real_world`, `regression`, `completeness`,
  `data_driven`, `performance`, `zed_fidelity`, `zed_simulation`: broader
  end-to-end and fidelity coverage.

These run with **no** Microsoft toolchain and **no** GUI.

The verified native build has a dedicated binary-level suite that covers successful NAVX emission,
syntax rejection with structured start/end ranges, manifest rejection, and the no-artifact-on-error
contract:

```bash
cargo build -p al-explorer
cargo test -p al-test-harness --test pack_native_verified
```

Do not confuse this always-on native test with `pack_native_validate` below: the latter deliberately
adds Microsoft `alc` as a compatibility oracle and is therefore environment-gated.

### Daemon IPC on Linux, macOS, and Windows

Daemon transport is selected by the host: Unix-domain sockets on Linux/macOS and per-user named
pipes on Windows. Run the protocol and binary-level checks together:

```bash
cargo test -p al-protocol
cargo build -p al-lsp -p al-explorer
cargo test -p al-test-harness --test cli_smoke --test extension_smoke
```

The protocol suite includes
`client::cross_platform_tests::local_transport_round_trip_uses_real_platform_backend`, which binds
and exchanges JSON-RPC over the actual host backend. The harness then proves that the compiled CLI
can auto-start the compiled daemon and receive a real response.

CI repeats these commands in the `windows-native` job on `windows-latest`. A Linux-to-Windows
cross-compile is useful as an additional compile check, but it is not sufficient transport coverage:
only a native Windows runner exercises the named-pipe connection and nonblocking I/O path. Linux and
macOS runs exercise the Unix-domain-socket backend.

## 3. GUI end-to-end (the actual editor)

For grammar / `languages/al/*.scm` / `extension.toml` / language-server-wiring
changes, or anything about how the extension behaves **in the editor**, use the
container harness (see [run-al-extension-in-zed] skill /
`crates/al-test-harness/editor-e2e/README.md`). It runs a **real headless Zed in
an isolated Podman container**, not on the host desktop.

```bash
crates/al-test-harness/editor-e2e/drive.sh                 # screenshot AL in Zed
crates/al-test-harness/editor-e2e/drive.sh --file src/Table50100.al
crates/al-test-harness/editor-e2e/drive.sh --compare --symbols DIR  # Zed and VS Code side by side, DIR holds .app symbol packages
```

Traps that make a "passing" e2e run lie:

- **A PASS means one `al-lsp` runs, the file is in front and its text is readable.** It
  does not check colours or layout. You must **open the screenshot**
  (default `target/zed-extension-screenshot.png`) and confirm the
  highlighting/behavior you changed.
- **The compiled extension artifacts are gitignored.** The harness rebuilds
  `extension.wasm` as a `wasm32-wasip2` component and rebuilds
  `grammars/al.wasm` from the current checkout before launch. It fails before
  Zed starts if the Rust artifact is a Preview 1 core module.
- **Grammar rev drift.** `extension.toml` `[grammars.al].rev` (Zed highlighting)
  must equal the `tree-sitter-al` submodule HEAD (native parsing).
  `make release-dryrun` checks this.
- **Never launch Zed/VS Code on the host, and never `pkill` an editor**. Zed
  shares one process across windows. A broad kill takes down the developer's
  real windows. The container exists precisely to isolate this.

## 4. Microsoft `alc` / semantic contract profile

These external-contract tests are `#[ignore]` in the self-contained Rust suite,
so `cargo test` reports them as ignored rather than passed. The strict profile
requires Microsoft's AL toolchain, a coherent dependency package cache, and
`dotnet`. A missing input prints `UNAVAILABLE` and exits non-zero.

```bash
AL_TOOL_PATH=<ext>/bin/linux \
AL_PACKAGE_CACHE_PATH=<project>/.alpackages \
  make microsoft-contracts
```

`AL_TOOL_PATH` accepts either directory Microsoft ships the compiler in: the
VS Code extension's `ms-dynamics-smb.al-<version>/bin/<platform>`, or the
`tools/<tfm>/any` directory of the
`microsoft.dynamics.businesscentral.development.tools` dotnet tool. Version
provenance is read from the extension's `package.json` or the tool's `.nuspec`
respectively.

The profile builds the semantic-feature LSP and `al-explorer`, runs the live
CodeAnalysis and CLI catalog contracts, the bridge restarts in one process
(`al-lsp/tests/semantic_restart.rs`), the `pack-native --validate` cases, all native-versus-`alc`
emitter differentials (including the Base Application/resource fixture), and
receiver-sensitive Zed built-in hover cases. It cannot silently omit the
package-backed arm. It passes with the default test threads and with
`RUST_TEST_THREADS=1`. The live bridge tests of one file run one after another
(`#[serial]`), because the bridge of a process answers one call at a time and
hover and completion wait at most 2 seconds for their turn.

When the pinned Microsoft AL extension changes, regenerate the Record methods,
property tables and built-in signatures with the same compiler. Use the directory
containing `Microsoft.Dynamics.Nav.CodeAnalysis.dll`.

```bash
AL_TOOL_PATH="$HOME/.cursor/extensions/ms-dynamics-smb.al-18.1.2842859/bin" \
  make record-methods property-catalog
```

The Record catalog drives both semantic-token classification and native
unknown-method verification. Generation fails if Microsoft returns fewer than
50 unique methods, and the Rust tests enforce uniqueness plus representative
methods that were absent from the former hand-written allowlists.
`make check-record-methods check-property-catalog` regenerates all three files
in a temporary directory and requires byte-for-byte matches. The ordinary
test suite also checks that their version labels agree. `make microsoft-contracts`
runs both checks before its live bridge and compiler contracts. The check
reports `DRIFT` when the extracted data changes. `PROVENANCE DRIFT` means
the data matches but `AL_TOOL_PATH` points to a different build. Point
it at the pinned toolchain, or move the pin deliberately with
`make record-methods property-catalog`.

To check the committed files without a Microsoft installation, run
`cargo run --locked -p al-semantic --example export_record_methods -- --check-bundled`.
It compares the Record catalog byte for byte with the export from the bundled
`TableClass` and checks that all three catalogs name the same compiler.
Release preflight runs this check when the Record or built-in export changes.
If the exporter changes but the Record methods stay identical, the release
must include an updated built-in export. The Microsoft contract checks still
regenerate the files from the DLL.

The .NET tool 18.1.43.24897 and extension 18.1.2842859 produced identical
built-in signatures. The server can use this bundled data on first open for
both versions. When moving the pin, compare fresh exports before adding a
matching .NET build. Other versions load their own compiler metadata.

`make microsoft-contracts` uses the build pinned in `record_methods.json`
(AL 18.1.2842859, the Cursor extension `bin/` directory). The
profile passed on it on 2026-10-27 with `AL_TEST_REQUEST_TIMEOUT_MS=120000` and
`AL_TEST_DIAG_TIMEOUT_MS=90000`. The 82 Record methods are the same as in the earlier
pin, dotnet tool 18.0.43.1464, which now stops at `PROVENANCE DRIFT`.

Do not treat that external profile alone as complete. After bridge or lifecycle
changes, also run the consumer finish gate:

```bash
cargo test -p al-semantic --all-features
cargo test -p al-workspace
cargo test -p al-analysis
cargo test -p al-test
cargo test -p al-lsp --lib --features semantic
```

Reminder: a plain `cargo build --workspace` links `al-lsp` against the **no-op
semantic stub** and rewrites `target/debug/al-lsp`. Only a `--features semantic`
build has the real bridge. Don't symlink the plain `target/debug/al-lsp` onto `PATH`.

## 5. Live Business Central contract profile

`make live-bc-contracts` is the strict service-backed profile. It does not skip
or pass when tenant coordinates, the declared BC version, or a bearer token is
absent: preflight prints `UNAVAILABLE` and exits 2. The underlying Rust test
stays `#[ignore]` in the self-contained suite so ordinary `cargo test` cannot
count an unattempted tenant check as green.

The default path copies the checked-in
`crates/al-test-harness/data/live_bc_contract_project` fixture to a temporary
directory, writes a non-secret launch profile for the declared tenant, gives the
app a monotonic four-part version, and supplies the exact test/breakpoint
metadata. Run:

```bash
AL_LIVE_BC_TENANT='00000000-0000-0000-0000-000000000000' \
AL_LIVE_BC_ENVIRONMENT='Sandbox' \
AL_LIVE_BC_COMPANY='CRONUS UK Ltd.' \
AL_LIVE_BC_VERSION='26.5.0.0' \
BC_ACCESS_TOKEN='<headless AAD bearer token>' \
  make live-bc-contracts
```

`BC_ACCESS_TOKEN` must be a Microsoft Entra/AAD bearer token. A username and
password are not accepted by the native profile. `BC_TOKEN` remains an alias
for existing automation. If both token variables are present they must contain
the same value. Disagreement fails closed before network access.

To exercise a different app, set `AL_LIVE_BC_PROJECT` and the complete custom
contract instead:

```bash
AL_LIVE_BC_TENANT='00000000-0000-0000-0000-000000000000' \
AL_LIVE_BC_PROJECT=/absolute/path/to/live-test-app \
AL_LIVE_BC_CONFIG='BC Online Sandbox' \
AL_LIVE_BC_TEST_CODEUNIT_ID=98100 \
AL_LIVE_BC_TEST_CODEUNIT_NAME='Live Contract Tests' \
AL_LIVE_BC_TEST_METHOD='PublishDebugAndSnapshot' \
AL_LIVE_BC_BREAKPOINT_FILE='src/LiveContractTests.Codeunit.al' \
AL_LIVE_BC_BREAKPOINT_LINE=13 \
AL_LIVE_BC_VERSION='26.5.0.0' \
BC_ACCESS_TOKEN='<headless AAD bearer token>' \
  make live-bc-contracts
```

Use the registered CDX demo Sandbox only. Supply its full tenant GUID.
The selected configuration must be unique and target the same tenant and
Sandbox as the first configuration used for symbols. If supplied,
`AL_LIVE_BC_ENVIRONMENT` must match the selected environment exactly.

Set `AL_LIVE_BC_COMPANY` to the company **name**. If omitted, the harness uses
the launch configuration's non-blank `startupCompany`, otherwise `CRONUS UK Ltd.`.
`bash scripts/live-bc-contracts.sh --preflight-only` checks local inputs only.
The live run requests company IDs and names before downloading symbols or
publishing. It requires one matching name (ignoring ASCII case and surrounding
input spaces). Blank overrides, missing or duplicate matches, invalid IDs and
paginated results stop the run. It never substitutes the first company.
Fixture requests use that ID. Live test runs and test snapshot capture and
replay use the returned name. Publication affects the whole environment.
A successful upload and a responding API cannot prove who owns an existing
app. Verify the fixture app ID and publisher in the Sandbox before running.

When you cannot reserve an exclusive debug account, use the same inputs with
`bash scripts/live-bc-contracts.sh --read-only`. This runs the ignored
`live_bc_read_only_contract` test only against the registered CDX environment
named `Sandbox`. The repository fixture uses a fixed in-memory target and
reads the checked-in files without generating or deleting a project. Custom
projects still require a matching launch configuration. Cargo can still write
build artefacts locally. Unlike local
preflight, it resolves the company live, checks the returned ID and name again
by ID, then requests one row each from `liveCustomers` and `liveWork` for that
company. The fixture must already be installed and the company needs a customer.
A missing page fails immediately. There is no publish fallback.

This subset excludes symbol download and publish to avoid package writes and
installation. It excludes DAP attach, live tests, debugging and snapshots of
live tests, snapshot debugging and profiling to avoid running jobs or opening
debug sessions. Its result covers only the reads and cannot count as full
release evidence.

The full summary reports eight named steps. The first failure fails the run and
all subsequent steps are marked SKIP. Every `al-explorer` call the test makes
carries `--tenant`. A custom project needs the same pieces as the fixture: a
test codeunit with the supplied breakpoint, codeunit 98103 from the fixture
(`src/LiveOutcomeTests.Codeunit.al`), and an API page
(`src/LiveContractApi.Page.al`, with the loop and the `LIVE_BC_SNAPPOINT` marker
line of the fixture) so debugging and snapshot debugging have AL code to stop in
and capture. Profiling samples page 98102 (`src/LiveWorkApi.Page.al`), which runs
a loop for each of up to 10000 rows.

The DAP, snapshot and profiling steps first require a row from each fixture API.
The customer request selects only one ID, so the company needs at least one
customer. The harness retries a 404 for up to 120 seconds after publication. The
first request to it detaches the debugger without a stop.

The attach binds to the next web service request of the same user, whatever it is.
A request from another program signed in as that user (a second test run, a daemon
call, a browser tab) that reaches Business Central between the attach and the
fixture GET takes the session. It hits no breakpoint, Business Central detaches,
and the step fails with `terminated` before a stop. Run the live tests with a user
that nothing else uses at the same time.

To repeat only the attach step, run the ignored test `live_bc_dap_attach_repeats`
with the same variables. `AL_LIVE_BC_DAP_RUNS` sets the number of attaches (10 by
default), and `AL_LIVE_BC_DAP_BEFORE=symbols,publish` runs those steps before each
one. With `AL_TEST_DAP_LOG=<file>` the adapter's stderr is appended to that file at
debug level for `al_dap`, and the test prints each GET with its UTC time, so the
two can be read side by side.

1. **publish** (`POST dev/apps`): the shared publish pipeline, which must report
   a completed upload/install step. The symbol download runs first so the
   compile finds the base app.
2. **DAP attach**: native DAP over its real `Content-Length` transport through
   initialize, attach to the next web service session, verified breakpoint,
   threads, stack, scopes, locals, evaluate, step, continue, and disconnect.
   A GET on the fixture's API page is the session that binds. The step checks
   the line it stops on and the value of `Total` before and after a step. The
   whole exchange has one deadline, `AL_LIVE_BC_TIMEOUT_SECS` (default 300).
3. **Live test run** checks one explicit skip, a pass, an assertion failure
   and a six-second timeout while the selected method is running.
4. **DAP from a live test** disconnects the CLI at a verified stop, starts a
   fresh debug run, reads `Total = 42` and continues to a pass.
5. **Live test snapshots** records one sample per method. The stable method
   matches on replay. The method that creates a GUID gives one divergence.
6. **snapshot debugging** (`snapshotdebugger/attach|status|finish`): start with
   `--break-on-next WebServiceClient` and a snappoint on the fixture API page,
   run `snapshot finish --wait-started 60 --after 5`, repeat a GET of the API page
   until that command ends, and run `snapshot show` on the zip. The zip must hold
   stops and every request must succeed. The detail lists the client type, the
   statuses, the stops and each request's status and duration.
7. **profiling** (`snapshotdebugger/attach`, execution context Profiling):
   `profile start`, one GET for 4000 rows of the work page (repeated up to 5 times
   while the status stays `Initialized`), `profile stop`, `profile analyze`. The profile must hold
   measured time for `OnAfterGetRecord` of the fixture page 98102, and its
   totals must fit in the recording. Failed checks leave files under
   normal project cleanup. The harness keeps no separate temporary copies
   of the zip or profile.
8. **symbol download** (`GET dev/packages`): `download-symbols --source server`
   downloads packages and leaves `.app` files in `.alpackages`.

The generated local project and snapshots are removed when the command exits.
A custom project receives normal build output and a temporary snapshot
directory, which is removed afterward. The fixture extension ("AL Live Contract") is intentionally
published/installed in the selected tenant and is not automatically uninstalled.
Use a disposable sandbox. Never commit credentials, tenant launch files, or
captured service data.

### Snapshot replay against Microsoft's adapter

`replay_parity_env_zip` replays one snapshot zip and compares snappoints, breakpoint, stops, stack
and variables with traces recorded from Microsoft's debug adapter. It needs no tenant:

```bash
AL_SNAPSHOT_PARITY_ZIP=/path/<context>.zip AL_SNAPSHOT_PARITY_ORACLE_DIR=/path/traces \
  cargo test --locked -p al-dap --lib replay_parity_env_zip -- --ignored --nocapture
```

The trace folder holds `oracle-<first 8 characters of the zip name>-<mode>.json` for the modes
`continue`, `next`, `stepin` and `breakpoint`, and one `golden-<same 8 characters>*.json` variable
dump. The breakpoint goes into the source file the adapter returns for the object, and a file that
does not exist is a difference. Keep the zip, traces and dump outside the repository, because they
hold tenant data. `.gitignore` covers their names except `*.zip`.

The dump follows Continue. The harness compares Globals and Locals three levels deep at
the initial stop and each subsequent Continue sample. An extra user breakpoint does not
consume a sample. A step can stay on one sample, so the harness compares the step's own
recorded variables (names, types and the first 80 characters of values). The log reports
`deep` and `host` counts separately. They overlap when both sources cover a stop.
`NotRecorded` counts stops with neither comparison. The frame and stop checks still run.

On 16 December 2026 both CDX archives matched all four original traces from AL
18.1.2842859. Continue and Breakpoint each matched five stops on one archive and two
on the other. Both breakpoints verified on the recorded line. Next matched one stop
each. Step In matched 201 stops each at the host cap, with 200 `NotRecorded` per trace.
Separate traces with the same operations, frames and breakpoint locations recorded
variables at every stop and matched with zero `NotRecorded`. A changed host value
failed Step In. In a mixed trace, changing a nested value at the second sample failed
Continue and Breakpoint even with that stop's shallow variables omitted.

### Recorded runs

One row per full run. Cells are PASS, FAIL or SKIP with a short reason.
Add a row after each run against a sandbox. Leave out tenant ids, tokens and
user names.

| Date | Commit | BC version | publish | DAP attach | test run | snapshot debugging | profiling | symbol download |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 2026-10-27 | 353fc565 plus the harness restructure | 29.0.54011.56136 (Sandbox) | PASS | FAIL: timed out waiting for a DAP message (AddBreakpoint answers null). Past that point the step could not pass either: it runs the test through `TestRunnerClient::run_codeunit`, which returns `LiveBcNotImplemented` | SKIP: no TestRunnerHub client | FAIL: the server answers 404 to status and finish for a context that attach accepted with a snappoint, so finish returns no zip | FAIL: 181 API requests over 60 s, the server returned an empty profile (`{"kind":1}`, no nodes or samples) | PASS |
| 2026-12-15 | 6b74cb78 plus the snapshot and contract changes | 29.1.57326.59368 (Sandbox) | PASS | PASS | SKIP: no TestRunnerHub client | PASS: 3 stops | PASS: 5.8 s in `OnAfterGetRecord` of a 6.0 s recording | PASS |
| 2026-12-16 | 57597f1c plus the CLI and live harness changes | 29.1.57326.59368 (CDX Sandbox) | PASS | PASS | PASS including DAP and replay | PASS with 3 stops | PASS with 8.86 s in a 9.19 s recording | PASS with 5 packages |
| 2026-12-16 | Same changes, repeat with the final wrapper | 29.1.57326.59368 (CDX Sandbox) | PASS | FAIL waiting for the web service stop | PASS including DAP and replay | PASS with 3 stops | PASS with 8.53 s in an 8.80 s recording | PASS with 5 packages |

The first 16 December run took 195.47 seconds. All eight steps passed, with zero
steps skipped and zero failed. One method intentionally skipped without
`--live` (exit 4). The runner checked codeunit 98100 and the individual
methods on 98103 against their selected IDs. The live pass returned 0, the
deliberate assertion returned 1 and the in-flight timeout returned 5 after
six seconds. Disconnecting the client at a verified breakpoint triggered
`StopTestExecution`. A fresh debug run read `Total = 42` and passed. Two
real test captures produced one matching replay (exit 0) and one deliberate
divergence (exit 1). The ordinary snapshot step is separate.

The first Rust run passed. Its shell wrapper changed during execution and
printed a second empty count. Replaying the table alone gave 8/0/0. With
the wrapper unchanged, the repeat took 330.35 seconds and reported seven
passes, zero skips and one failure (exit 1). The separate web service DAP
attach received a termination event before a stop. All three live test
steps passed again, including both stops inside the test method.

Notes on the failing cells of the first run:

- Snapshot debugging: `attach` with the same body, URL and cookie succeeds and
  stays `Initialized` when sent with curl or Python. The same attach sent by the
  daemon is dropped by the server at once. A session started without a
  snappoint works. On BC 29.1 the cause of the 404 was that the captured request had
  ended before the finish.
- Profiling: the fixture app sets `resourceExposurePolicy.allowDebugging`. The
  server still returns an empty sampling profile for the API page loop. On BC 29.1
  the cause was the length of the request: it ran about 16 ms of AL, less than one
  sampling interval.

## 6. Reproducible generated artifacts

`make repro-artifacts` proves the committed generated outputs can be regenerated
from their sources with **no diff**:

- It regenerates the committed Zed language package (`make language`) and runs
  `git diff --exit-code -- languages/`. A non-empty diff means a generator input
  changed without `languages/al` being regenerated. Run `make language` and
  commit.
- It runs `gen-zed-index` twice and diffs the two outputs to prove the Zed
  `extensions/index.json` generator is deterministic. `gen-zed-index` writes to
  stdout and has **no committed baseline** in this repo (the editor-e2e harness
  generates it on demand into `target/`), so the committed-artifact diff target
  is `languages/al`. The index is checked for determinism only.

`scripts/check-release-hygiene.sh` independently enforces that `languages/al` is
current (it runs the generator and fails on any diff), and that the generated
grammar/query/data/theme artifacts exist. `make release-dryrun` calls it.
Its pinned `--full-regenerate` profile also derives `AL_TOOL_PATH` from the same
Microsoft extension snapshot and requires the checked-in Record method catalog
to match that DLL exactly.

`make repro-artifacts` is deliberately narrower than full grammar regeneration.
After changing grammar or generator inputs, additionally run:

```bash
cd tree-sitter-al
cargo test --all-targets
cargo test --manifest-path generator/Cargo.toml --all-targets
tree-sitter generate
tree-sitter build -o target/al-parser.so
tests/run_repo_tests.sh
```

The repository suite clones the repositories configured in
`tests/test_repos.toml` and reports the parse rate. Record the tested repository
revisions and the per-repository results. The corpus measures compatibility. It
does not replace focused valid/invalid fixtures or editor inspection.

The same clones check Sort Members and the formatter:

```bash
AL_CORPUS_DIR="$PWD/tree-sitter-al/tests/.repos" \
    cargo test -p al-syntax --test corpus_transforms -- --ignored --nocapture
```

Every file is sorted, parsed and sorted again, then formatted, parsed and formatted again. The
test fails on a new syntax error or on a second run that changes the text, and prints the revision
of the checkout, the path and the first member that differs. `AL_CORPUS_DIR` can also name one
checkout. `AL_CORPUS_THREADS` sets the thread count (default 4) and `AL_CORPUS_REFUSED=1` lists the
files that sorting refuses with the reason. 35,855 files take about 11 minutes in a debug build.

## 7. Release dry-run

`make release-dryrun` is a release-readiness gate. It does not publish, but it rewrites files in the
checkout (step 11 regenerates `languages/al`). The release hygiene checks
refuse to start a generator while `git status --porcelain -- languages/al tree-sitter-al`
lists any change, so commit or revert those paths first. Its numbered output is the authoritative order:

1. Grammar crate tests: `cargo test --all-targets` in `tree-sitter-al`.
2. Grammar generator tests: `cargo test --manifest-path generator/Cargo.toml --all-targets`
   in `tree-sitter-al`.
3. Focused grammar fixtures and the pinned external repository corpus:
   `tree-sitter-al/tests/run_repo_tests.sh`, then the sort and format check over the same clones:
   `cargo test -p al-syntax --test corpus_transforms -- --ignored`.
4. Grammar package-manifest listing: `cargo package --list` in `tree-sitter-al`.
5. Binary-download repository-slug consistency: `scripts/check-repo-consistency.sh`
   and `scripts/test-use-api.sh`.
6. ShellCheck over `scripts/`, `plugin/scripts/`, the editor-e2e harness scripts
   and the grammar test scripts, the same file set as the `ci` job in `ci.yml`:
   `make shellcheck`.
7. Stale `crates/<name>` documentation-path rejection: `scripts/check-doc-paths.sh`.
8. Release hygiene: product-version alignment (root `zed-al` =
   `extension.toml` = `al-lsp` = `al-explorer` = their `Cargo.lock` entries),
   submodule/grammar-revision alignment, commit-SHA pinning of every workflow
   action, required generated assets, and `languages/al` currency:
   `scripts/check-release-hygiene.sh`.
9. Release script tests: `scripts/test-release-scripts.sh`. This step needs `jq` on the `PATH`.
10. Dev-install script tests: `scripts/test-dev-install.sh`.
11. Reproducible generated artifacts: `make repro-artifacts`, including
    language-package regeneration/diff and deterministic Zed-index generation.
12. Workspace formatting (`cargo fmt --all -- --check`), `clippy -D warnings` for
    the workspace and for `zed-al`, and the benchmark harness contract tests
    (`python3 -m unittest` over `benchmarks/scripts`).
13. Dependency policy: `cargo deny --workspace check`, the `deny.toml` license,
    advisory, source and banned-crate policy.
14. Unused dependencies: `cargo machete` in the workspace.
15. Native workspace build (`cargo build --workspace --exclude zed-al`) plus the
    real semantic-feature `al-lsp` binary.
16. Full native workspace tests: `cargo test --workspace --exclude zed-al`.
17. `al-semantic` and `al-lsp` clippy and tests under the `semantic` feature,
    which is where every `unsafe` CLR FFI block in the workspace lives.
18. Host tests for the actual Zed extension (`cargo test -p zed-al`), then the
    release WASM build (`cargo build -p zed-al --target wasm32-wasip2 --release`)
    and the WASM component check.
19. Perf bench: `cargo bench -p al-lsp --bench perf` with the short warm-up,
    measurement and sample settings the `ci` job uses.
20. `cargo package --list` for every publishable library crate. This validates
    local package manifests/content without pretending that unpublished
    workspace dependencies already resolve on crates.io.
21. Claude Code plugin validation: `make plugin-validate`.
22. Rustdoc with warnings denied: `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --exclude zed-al --no-deps`.

Stages 6, 13 and 14 print a skip note instead of running when `shellcheck`,
`cargo-deny` or `cargo-machete` is not installed. CI installs all three, and a
tag push waits for the whole `CI` workflow to succeed, so a local skip is not a
pass on the release path. Run `make shellcheck` or `make deny` on their own to
check one of them. `cargo-machete` has no make target, so run `cargo machete`
directly.

Registry publication has a separate strict gate:

```bash
make crates-publish-dryrun
```

It runs `cargo publish --dry-run --no-verify` for every publishable library and
returns non-zero if any crate is blocked or fails. No dependency-resolution
failure is converted into a successful release result. Before the first real
library publication, publish in dependency order: the owned grammar package is
`tree-sitter-al-bc` (consumed locally through the `tree-sitter-al` Rust alias),
followed by foundation crates and then their dependants. The Zed extension
release does not upload these independent libraries.

After the tag, `.github/workflows/release.yml` builds and publishes the release assets, including
`binary-checksums.txt`. After the registry entry exists, check it shows the version.

## Minimal reproducible-report template

When you find a bug or verify a change, file the result in this shape so it can
be acted on or dismissed (this mirrors how `Docs/current-limitations.md` cites
evidence):

````markdown
### <one-line summary>

- **Layer:** parser | symbols | semantic | format | lint | LSP | daemon | MCP |
  CLI/TUI | grammar/editor | emit/compile | DAP | docs
- **Commit / branch:** <git rev-parse --short HEAD> on <branch>
- **Environment:** OS, `cargo --version`, AL_TOOL_PATH set? (y/n), `--features semantic`? (y/n)
- **Command (verbatim):**
  ```bash
  <the exact command you ran>
  ```
- **Expected:** <what correct output/behavior looks like>
- **Actual:** <the real output, pasted rather than paraphrased>
  ```text
  <relevant output / assertion failure / screenshot path>
  ```
- **Verification done:** which layer's check from this guide you actually ran,
  and whether you observed the result (output asserted / screenshot opened) vs.
  only built. Say so honestly if you ran a subset.
- **Evidence:** file:line citations (e.g. `crates/al-analysis/src/queries/hover.rs:42`)
````

[run-al-extension-in-zed]: ../crates/al-test-harness/editor-e2e/README.md
