# Native `.app` Emitter & Build Pipeline

**Modules:** `crates/al-emit/src/` (verification + emitter), `crates/al-compile/src/lib.rs`,
`crates/al-publish/src/lib.rs`, `crates/al-project/src/{toolchain,config}.rs`,
`crates/al-bc/src/{launch,bc_client}.rs`. **Status:** shipped, with limits.
Builds use Microsoft's `alc` when the toolchain is found and fall back to the native emitter when it
is not. `al.useOfficialCompiler` forces either: `true` is `alc` (an error without a toolchain),
`false` is native. The known differences between the two packages are in
`Docs/current-limitations.md`.
Every build result names the backend that ran. When auto mode fell back to native it also says why.

The pure-Rust compiler back end produces a Business Central `.app` directly from source without
`alc`, .NET, or the C# bridge. It is the fallback for daemon `compile`, LSP `al.compile`, publish, and
DAP launch when no toolchain is found, and the backend of `pack-native`. Microsoft's `alc` remains available for full compiler semantics and compatibility
validation.

The default native path parses and verifies the project, returns structured file/range diagnostics,
rejects blocking errors, reopens the produced package, and atomically replaces the previous artifact
only after all checks pass. These checks do not require Microsoft tooling.

## What an `.app` is, and what the emitter produces

A BC `.app` is a 40-byte **NAVX** header followed by a Deflated **ZIP** containing:
`NavxManifest.xml`, the AL source files, a `SymbolReference.json` (the compiled symbol surface),
OPC metadata (`[Content_Types].xml`, `DocComments.xml`, `MediaIdListing.xml`), an implicit
entitlement under `entitlement/<app-id>.xml` when permissions exist, per-profile
symbol-reference files, and, when supported translatable properties are
present, an XLIFF localization file. The native emitter builds the verified subset
from `app.json` + source + referenced package symbols.

Current XLIFF extraction covers supported object/field captions, named page and
request-page control captions/ToolTips, page-action captions/ToolTips, and
page-extension added-control captions/ToolTips and modified-control ToolTips at
their runtime gates. The current self-contained and Base Application fixtures
match `alc` byte-for-byte, including trans-unit IDs/order, object targets, notes,
and metadata. The order alc uses for each XLIFF file is described under **Unit
order** in `Docs/features/xliff-translation.md`. Report-layout captions are intentionally not extracted because
current `alc` 17 omits them from XLIFF. The logo, the screenshots, the files
of `resourceFolders` and `publicResourceFolders`, and report layouts are copied byte for byte. A file
that no field and no object names stays out of the package, as with `alc`.

## Pipeline (`crates/al-emit/src/`)

| Stage | File | What it does |
| --- | --- | --- |
| Orchestrate | `project.rs` | Load `app.json`, scan `.al` files (sorted for determinism), parse external symbols (cached), build `SymbolReference.json`, assemble the `.app`. |
| Extract objects | `symbol_extract.rs` | Walk tree-sitter trees → objects, fields, keys, methods, properties, enum values, page controls/actions, query elements, report layouts, permissions. |
| Build symbol ref | `symbol_reference.rs` | Merge project + external symbols. Emit groups in `alc`'s exact order. Generate per-object JSON, method IDs, TypeDefinition shapes. Per-profile symbol references. |
| Method IDs | `method_id.rs` | Reverse-engineered `alc` method-ID hashing (FNV-1 over UTF-16LE + Microsoft `Hash.Combine`, system-codeunit adjustment). |
| Manifest | `manifest.rs` | `app.json` → `NavxManifest.xml`: every field `alc` writes, with its order, defaults and casing. |
| Declared files | `resources.rs` | Find the logo, the screenshots and the files of the resource folders, check them against the rules of `alc`, and write the `resources/` entries with `PackagedResources.json`. |
| Assemble | `assemble.rs` | Generate OPC parts, implicit entitlements (Table→TableData RIMD + Execute, others→Execute), XLIFF (FNV name-hash trans-unit IDs), then write the package. |
| Write package | `package.rs` | Build the 40-byte NAVX header (magic, format v2, random GUID, ZIP length) + Deflated ZIP. |

### `alc` compatibility

Compatibility depends heavily on the shape and identifiers in `SymbolReference.json`:

- `method_id.rs` reproduces `alc`'s FNV-1 hash over **UTF-16LE** method names plus Microsoft's
  `Hash.Combine` (`((h<<5)+h+(h>>27))^h2`) and the system-codeunit positive-range adjustment.
- `serde_json` is configured with `preserve_order` so `Map` keeps insertion order and reproduces
  `alc`'s key ordering.
- Page extension layout moves preserve the base page's control IDs, field types,
  source expressions and nested controls in the requested order. The emitter
  resolves anchors against pages in the project. When an external page supplies
  no control definitions, the move retains its anchor and omits unresolved controls.
- A focused golden fixture checks serialized `SymbolReference.json` bytes. The differential fixture
  compares parsed JSON values because archive metadata and output ordering are not a general
  byte-for-byte package contract. The benchmark harness additionally compares complete entry sets,
  JSON semantics, manifest semantics apart from build provenance, and navigation semantics apart
  from the deliberately random control GUID.
- The env-gated Base Application differential requires no checked-in Microsoft
  packages. Point `AL_TOOL_PATH` at the directory containing `alc.dll` and
  `AL_PACKAGE_CACHE_PATH` at an existing package-cache directory, then run
  `make microsoft-contracts` with `AL_TOOL_PATH` and
  `AL_PACKAGE_CACHE_PATH` set.
  Known to pass on AL 18.1.2842859 (the Cursor extension `bin/`, the `record_methods.json` pin),
  checked on 2026-10-27. Under heavy machine load the `zed_simulation` builtin tests need
  `AL_TEST_REQUEST_TIMEOUT_MS=120000` and `AL_TEST_DIAG_TIMEOUT_MS=90000`. Interface ids follow alc's `CalculateInterfaceId` except the step that
  folds in extended interface ids, which is not ported.
  The fixture covers external page/table/report bindings, direct `modify`
  properties, page customization defaults, a report layout, and an app logo.
- `.app` selection prefers the manifest-derived `{publisher}_{name}_{version}.app` name.

## Build orchestration (`crates/al-compile/src/lib.rs`, `al-project/src/toolchain.rs`)

`al-compile` wraps the Microsoft `dotnet alc` path for when it is requested: it runs the compiler in a
per-invocation temporary directory and moves the completed `.app` into the project root. It is
asynchronous, cancellable, timeout-aware (`AL_COMPILE_TIMEOUT_SECS`, default 600 s), and
`kill_on_drop`. Compiler
output is normalized into structured diagnostics. `toolchain.rs` discovers ALTool/`alc.dll`,
CodeAnalysis, the analyzer DLLs, and `.NET`, sets `DOTNET_ROLL_FORWARD=Major` so net8.0 tools run on
newer runtimes, and locates `altool` for `al.useOfficialLsp` (altool `launchlspserver`).

## Manifest reader (`al-types/src/app_json.rs`)

`AppJson::read` reads `app.json` once into typed values and returns the problems it found, each with
the field path (`dependencies[1].version`) and a code. The workspace index, the native build, the
native editor check, ID allocation and the translation queries use it, so one field has one meaning
in all of them. An absent optional field has the default of `alc`, and `false` is a value like any
other. The build and ID allocation stop on an error. The index and the translation queries keep the
fields that are right. `crates/al-emit/tests/fixtures/manifest_cases.json` holds one manifest per
case with the code of `alc` next to the native one, and
`alc_and_the_native_build_agree_on_each_manifest` compares the list with the compiler.

## Declared files (`resources.rs`)

The folders of `resourceFolders` come first, then the ones of `publicResourceFolders`, each with its
files sorted by name. A resource is named after its path below the declared folder. An `.al` file in
such a folder is a resource and, when it is in the project, also a source file. The limits are the
ones of `alc` for each folder: 256 files, 16 MB for a file, 128 MB in total, no empty file, no name
over 250 characters and none of the prohibited file types. The publisher Microsoft has no limit on
size and count. All problems are reported together with the other diagnostics, before a package is
written.

The native build refuses more than `alc` in these cases, with `ALN0108`:

- A path outside the project, or a link that leaves the project.
- A link to a folder inside a resource folder.
- A folder with a slash at the end. `alc` drops the first letter of every file name.
- A `#`, `?`, `:` or `\` in a file name. `alc` stops with an exception or cuts the name.
- Two resources whose names differ only in case. `alc` loses the second file.

`native_resources_and_manifest_fields_match_alc` compares the bytes of every packed file and the
whole manifest with `alc`.

## Native verification gate (`verification.rs`)

The emitter consumes one source snapshot and uses the same parse tree for verification and symbol
extraction. A native build succeeds only when the verifier has no blocking errors.

```text
source snapshot + app.json + dependency fingerprint
             │
             ▼
  native parse / project verification ──► structured diagnostics
             │ no blocking errors
             ▼
        symbol extraction ──► package assembly ──► reopen/integrity check ──► atomic replace
```

The shipped verifier performs:

| Layer | Checks | Build behaviour |
| --- | --- | --- |
| Project input | parseable `app.json`. Non-empty identity fields. Valid app/dependency GUIDs and four-part versions. Valid `idRanges`. Unique dependency IDs. Every present field has the type `alc` reads, and its runtime and target allow it. Readable source files. Declared dependency packages present in the exact configured package paths. Object IDs inside `idRanges` | `ALN01xx` and project diagnostics block before emission. |
| Syntax | tree-sitter `ERROR` and missing nodes in every `.al` file, including truncated constructs | Three shapes report alc's codes, checked against alc 18.1.43 errorlogs in `crates/al-syntax/tests/fixtures/alc`. A statement without its `;` that is followed by another statement reports `AL0111` "Semicolon expected. Add a semicolon (;) to terminate the statement." on the first token of the next statement (a following `if` included). A missing `)` reports `AL0104` "Syntax error, ')' expected" on the token that stands where it belongs. A missing `end` before the next `procedure` reports `AL0104` "Syntax error, 'end' expected" and "Syntax error, ';' expected", both on that `procedure` keyword. alc stops there, native then adds the errors tree-sitter raises while recovering as `ALN0001` "Syntax error", so a missing `end` gives more diagnostics than alc. Every other syntax error reports `ALN0001` with the parser's message. Both carry file and exact 1-based UTF-16 start/end range and always block. The editor diagnostic uses the same table, so its code is the alc code for the mapped cases and `syntax` otherwise (finding journey-15). A file that is not valid UTF-8 blocks with `ALN0002` on that file rather than failing the build. Every file is parsed with the `preprocessorSymbols` of `app.json`, so objects, diagnostics, translations and the symbol file come from the active branches. Microsoft compares symbol names case-sensitively and the grammar does not, so a condition that names a symbol in another case than `app.json` blocks with `ALN0003` on that directive. |
| Declarations | duplicate object IDs/names. Duplicate field IDs/names. Duplicate enum ordinals/names. Duplicate procedure signatures/parameter names. Unknown key/field-group fields | `ALN1xxx` diagnostics point at the complete object declaration range and block emission. |
| Declared bindings and contracts | extension targets, implemented interfaces, declared object subtypes (`Record`, `Page`, `Codeunit`, `Report`, `XmlPort`, `Query`, `Enum`, `Interface`) and `SourceTable` references resolve against project plus dependency symbols. Locally declared interface methods must be implemented | `ALN2xxx` diagnostics block emission. |
| Permissions | permission object kinds/flags are validated and permission targets resolve against project plus dependency symbols | `ALN21xx` diagnostics block emission. |
| Body types and control flow | `crates/al-emit/src/type_check.rs`, on the syntax tree and the binding symbols. Duplicate names, unknown types and objects, conversions in assignments, `exit` values and conditions, call arity, argument types and `var` arguments for project procedures, `break`/`continue` outside a loop, `not` on a type that is not Boolean or a number. Each finding uses the code `alc` prints. Event subscriber parameters against a local publisher (`ALN2301`). Publisher bodies/contracts absent from source-free dependency packages are an explicit Microsoft compatibility boundary. | A proven fact is an error and blocks emission. `ALN2203`, `ALN2204`, `ALN2209` and `ALN2210` are advice on code `alc` accepts and do not block. A name a missing package could declare is the information `ALN2005`, and the build is written. |
| Artifact integrity | reopen NAVX/ZIP. Reject duplicate/empty required entries. Compare the exact embedded AL source-path set with the verified snapshot. Parse the generated manifest and `SymbolReference.json`. Compare package id/name/publisher/version with `app.json` | `ALN3xxx` failures discard the staged artifact. |

### Native diagnostic codes

The JSON shape is stable across `pack-native`, shared `CompileResult`, daemon/MCP compile, and LSP
publication: `file`, `line`, `column`, `endLine`, `endColumn`, `severity`, `code`, and `message`.
Positions are 1-based at the build/daemon boundary and converted to 0-based UTF-16 ranges for LSP.
The Microsoft `alc` text parser cannot recover an exact end range, so its `endLine`/`endColumn`
remain `null`. Native diagnostics preserve both endpoints.

| Codes | Meaning |
| --- | --- |
| `ALN0000`–`ALN0003` | Native build infrastructure failure, AL syntax error, a source file that is not valid UTF-8, or a preprocessor directive that names a symbol in another case than its definition. |
| `ALN0100`–`ALN0106` | Invalid JSON, missing/invalid identity fields, invalid ranges/dependencies, or duplicate dependency IDs. |
| `ALN0107` | An error for the old targets (`Extension`, `Internal` and the like) on a runtime below 11.0, which the native writer does not support. A warning for a `target` that does not exist, which is built for Cloud, and for a `runtime` later than 18.0. |
| `AL0317`, `AL1156` on `app.json` | A repeated property in the same object blocks the build. Comments before or inside the root object give one warning. See [native manifest checks](../reference/cli-commands.md#native-manifest-checks). |
| `AL0124`, `AL0436`, `AL0512`, `AL0666`, `AL0667`, `AL1034` to `AL1152` on `app.json` | A field of `app.json` with the wrong type, a value outside its list, or a field that the runtime or target of the app does not allow. The code and the rule are the ones of `alc`, and the message names the field path. |
| `AL0857` to `AL0863`, `AL0866`, `AL1001` on `app.json` | A resource folder that does not exist or breaks a limit of `alc`, or a logo or screenshot that does not exist. |
| `ALN0108` | A declared file or folder that `alc` packs wrongly or that is outside the project. |
| `ALN0109` | A warning for a feature in `app.json` that changes the translation files of `alc` and not the native ones. The message names the feature. |
| `ALN1001`–`ALN1003`, `ALN1007`, `ALN1008` | Duplicate object ID or name, an ID outside `idRanges`, a declared dependency with no loaded package, or two objects whose names map to the same package entry name. |
| `ALN1101`–`ALN1107` | Duplicate fields, enum values, procedures/parameters, or invalid key/field-group field references. |
| `ALN2001`–`ALN2004` | Unresolved extension target, interface, declared object subtype, or `SourceTable`. |
| `ALN2101`–`ALN2106` | Unsupported permission object type, invalid permission flags, unresolved permission target, a missing local interface member, forbidden page-customization ToolTip, or a duplicate locally added page control. |
| `ALN2005` | Information: a name or member that a dependency not loaded at the version `app.json` asks for could declare. The build is written. |
| `ALN2203`, `ALN2204`, `ALN2209`, `ALN2210` | Warnings on code `alc` accepts: a procedure with a return type and no `exit(value)`, a bare `exit` in such a procedure, an unknown call in a page, and a conditional `exit(value)` with no unconditional return. |
| `AL0121`, `AL0122`, `AL0123`, `AL0126`, `AL0130`, `AL0133`, `AL0134`, `AL0135`, `AL0137`, `AL0139`, `AL0155`, `AL0173`, `AL0185`, `AL0196`, `AL0873` | Body checks with the code and message `alc` prints: duplicate return value, local or global names, implicit conversions the verifier can rule out for known types, a missing argument, a `var` argument that is not a variable, an argument of the wrong type, an unknown type, no overload for the argument count, `break` outside a loop, `exit` with a value in a procedure without a return type, `not` on a wrong type, an unknown object, an ambiguous local call with identical numeric arguments and reversed parameter types, and `continue` before runtime 15. Errors. |
| `ALN2301` | An `[EventSubscriber]` with a parameter that the locally declared publisher does not declare. Parameters match by name, so a subscriber may declare fewer. |
| `ALN2405` | An unknown field property. |
| `AL0118`, `AL0132` | Tree-based name and member binding (`crates/al-emit/src/binding.rs`), with the code and message text `alc` prints. `AL0118`: a bare name or bare call that no local, parameter, global, procedure, implicit variable, builtin or table field resolves. `AL0132`: a member of a `Record` variable (or `Rec`/`xRec`) that the table and its table extensions do not declare, quoted or not. Both are errors: the build fails and no `.app` is written. The editor publishes the same pass as native diagnostics without the bridge. |
| `ALN2501` | A report layout whose `LayoutFile` is not found in the project. |
| `ALN3001`–`ALN3006` | Unreadable/corrupt artifact, missing/empty or duplicate entries, source-snapshot mismatch, generated metadata parse failure, or package identity mismatch. |

`build_verified_app_from_project` preserves all structured diagnostics.
`build_app_from_project` is the simpler API and also refuses invalid input. `native_compile` maps the
native diagnostics into the shared `CompileResult`, writes through a staged temporary file, syncs it,
and atomically persists it. Daemon compile/package, LSP `al.compile`, MCP `al_build`, publish, DAP
builds and `pack-native` therefore share the same native correctness boundary.

Workspace-aware daemon builds add `al-analysis::native_workspace_diagnostics` before emission. With
native lint enabled (the default), its `AL-NC*` object/project checks and resolved call/event-graph
transaction rules are shared with editor diagnostics. Error-severity findings block the build and
warnings are returned with the successful result. The daemon reports
`verificationLevel: native-syntax-project-binding-symbol-graph`. Direct `pack-native` reports the
lower, always-on `native-syntax-project-binding` gate. Both run the same body checks. `publish`
refuses a package the native emitter would build unless `--allow-unverified-native` is passed, and
its first step names the compiler and this level. A debug launch needs `allowUnverifiedNative: true`
in its configuration.

### Build profiles

| Profile | Default? | Microsoft dependency | Intended use |
| --- | --- | --- | --- |
| **Native verified** | Fallback | None | Run the shipped syntax/project/declaration/binding/integrity checks, then emit. |
| **Native + compatibility** | No | Required for the extra check | `al-explorer pack-native --validate`: run native verification first, then compile the source with `alc`. An `alc` error stops the build. The entry names, manifest, symbol file, images, report layouts and resources of the two packages are compared and the differences are named. |
| **Official build** | Yes, when the toolchain is found | Required | `al.useOfficialCompiler` unset or `true`: `alc` both validates and emits. |

Microsoft compatibility checking does not sit on the default critical path:

- never require .NET/ALTool for the default native profile.
- Run native syntax/project checks first, so obviously broken code never starts the CLR or `alc`.
- Invoke it only for explicit `--validate` compatibility checks or the explicit official build.
- Run it once per project, never once per file.
- Use differential verification in this repository's test suite: compare native diagnostics and
  accept/reject decisions with `alc` across fixtures, then turn mismatches into focused native
  verifier work.

If `--validate` is requested but Microsoft tooling is unavailable, the command fails closed. It does
not silently downgrade. This keeps Microsoft tooling an oracle and compatibility safety net rather
than an architectural dependency.

### Performance measurement

Verification parses each file once and package assembly reuses that tree-derived model. Referenced
package symbols remain cached in-process by the selected package-path fingerprint, preserving the
dominant warm-build optimization. The release harness measures process/package-index-cold,
warm-unchanged, and one-file-edit states, alternates backend order, discards round zero, and records
machine load for every sample. “Process cold” means a fresh benchmark process and fresh in-process
indexes. It does not claim an OS page-cache flush. Native builds publish their input, dependency
index, verification, emission, artifact-check, and output-write phases. Microsoft `alc` exposes
only total wall-clock time, so its total is never presented as a phase-equivalent comparison.

## Publish (`al-publish`, `al-bc/src/launch.rs`, `al-bc/src/bc_client.rs`)

`al-publish` resolves a `launch.json`/`.zed/debug.json` config, compiles (with `alc` when found, native otherwise), and
uploads the `.app` to the BC dev API, optionally through **RAD** incremental deploy when `app.json` has
an id, which must be a GUID. Each phase (`PublishPhase::Compile`/`Upload`/`Rad`) is tracked.
`launch.rs` parses the debug configs and builds dev-endpoint URLs for on-prem vs cloud with tenant
validation, sent as the BC dev API's documented `?tenant=` query parameter. `bc_client.rs` is the
hardened REST client (size caps: 500 MB upload / 16 MB JSON / 500 MB binary, error-body redaction
of bearer tokens, Basic credentials, passwords and secrets, case-insensitively).

Reachable as `al-explorer publish [--config <name>] [--incremental]`, which calls the daemon's
`publish` method. That method calls `al_publish::publish` and adds no pipeline of its own.

Native DAP launch does **not** go through `al-publish`. `al-dap`'s `bc_debug/rest.rs` and
`al-publish` both post a multipart form to `{base}/dev/apps` (Microsoft's route,
`AppsApiClient.cs:38-72`), `al-publish` with credentials from `BC_ACCESS_TOKEN` or
`BC_USERNAME`/`BC_PASSWORD`, the debugger with the OAuth token from its own sign-in. Publish
succeeds when BC answers with an HTTP success status. The response body is not read, as in
Microsoft's client (`AppsApiClient.cs:66`). RAD is the same route with `IsRad=true`. Not yet run
against a live server yet.

`bc_client.rs` implements only that one BC dev endpoint, `POST /dev/apps`. It does
**not** implement extension install/uninstall, an application-status query, or an AAD device-code
sign-in flow. `AuthMethod::AAD` requires a pre-provisioned bearer token in `BC_ACCESS_TOKEN` (or the
legacy `BC_TOKEN`) and otherwise fails fast with `MissingCredentials`. `AuthMethod::Windows`
authenticates via plain HTTP Basic using `BC_USERNAME`/`BC_PASSWORD`. It is **not** an
NTLM/Negotiate handshake, so a BC server that requires genuine Windows-integrated auth (and rejects
a Basic fallback) will not authenticate through this client.

## Benchmarks

[`BENCHMARKS.md`](../../BENCHMARKS.md) records the comparative measurement contract and current
release evidence.
[`Docs/benchmarks.md`](../benchmarks.md) documents the deterministic Criterion benchmarks used for
native parser, interpreter, symbol-index, graph, and completion regressions. Quantitative
native-versus-`alc` claims are made only from committed raw results that satisfy every validity and
package-semantic-equivalence check.

> **Coverage boundary.** The native verifier rejects syntax, project/declaration integrity, declared
> symbol bindings, deterministic local interface contracts, permission targets/flags, and locally
> resolvable procedure/event contracts. Microsoft-wide type inference, path-sensitive reachability,
> source-free package event binding, and analyzer policy remain compatibility-gated. Use `pack-native --validate` for an
> additional Microsoft compatibility gate or `al.useOfficialCompiler: true` when exact `alc`
> semantics are required.
>
> **Parity with `alc` is measured on fixtures.** Archive, manifest, symbol, documentation and
> translation parity holds for the fixture projects. The known differences are listed in
> `Docs/current-limitations.md`. `pack-native --validate` names the differences for a project. Builds
> use `alc` by default when it is installed.
>
> **Errors are proven, the rest is advice or undecided.** The body checks report an error only for
> what the declarations prove, under the code `alc` uses. An expression whose type is not known
> here gives no diagnostic, so a clean native build does not mean `alc` would accept the project.
> `crates/al-test-harness/tests/native_checks.rs` builds each case of a table of invalid programs
> and valid controls through `pack-native` and the daemon, and its ignored tests compare the table
> and every conversion pair with `alc`. `crates/al-emit/tests/corpus_native_checks.rs` runs the
> checks over the BCApps and ALAppExtensions apps: on 419 W1 apps it reports no error `alc` does
> not.
>
> **What the binding pass checks (`AL0118`, `AL0132`).** It runs on the syntax tree of codeunits,
> tables, table extensions and pages whose source table is known, and reports only what the
> declarations prove. It skips files with syntax errors or preprocessor directives, code under
> `with`, and report, query, XMLport and page extension scopes. A bare call to an undeclared
> procedure (`NoSuchProc();`, `x := NoSuchFunc(1);`) reports `AL0118` in codeunits without
> `TableNo` and in tables. The name is valid when the object declares it, when it is a builtin or
> global function (a list taken from an `alc` probe) or, in a table, a Record method. Calls in
> pages, table extensions and the other kinds are not checked, because the base object's procedures
> are not loaded. `AL0132` needs the table in the workspace or a loaded package. Type mismatches,
> overload resolution and other type rules outside `type_check.rs` still need `alc` or the bridge. On the reference project `alc` reports 0 errors and the native pass 0.
> Findings: `journey-02-pack-native-accepts-unquoted-missing-field`,
> `journey-03-lsp-undeclared-identifier-no-diagnostic`.

## Microsoft comparison

| Aspect | This project | Microsoft `alc` |
| --- | --- | --- |
| Implementation | pure Rust | .NET application |
| Work performed | parse → native verify → emit → package integrity check | parse → bind → type-check → emit |
| Comparative performance | Native phase telemetry plus total wall time | Total wall time (no comparable phase telemetry exposed) |
| Build-time validation | partial: native syntax, project, declaration, binding and body type checks block the build on what they prove | **yes**: authoritative Microsoft semantics |
| Optional parity | `pack-native --validate` runs native first, then `alc` | reference |
| Output fidelity | Archive/manifest/symbol parity is measured on the self-contained, dependency, small-through-XL, and focused Base Application fixtures only. Byte-identical XLIFF on translatable fixtures. Known differences are in `Docs/current-limitations.md` | reference |
| Availability | fallback when `alc` is absent. Runs anywhere | default when found, or `al.useOfficialCompiler: true` |

## Why this approach

Paying `alc`'s startup and full semantic cost on every edit gives up much of the native toolchain's
advantage, but packaging unchecked code and relying on a later server rejection is not a complete
compiler workflow. The intended balance is a fast, deterministic native verification-and-emission
path for every build, with Microsoft validation used deliberately at the documented compatibility
boundaries. Deterministic file ordering, content/dependency fingerprints and in-process caches make
repeated verified builds reproducible without weakening the verification gate.

## How to use

- **CLI:** `al-explorer compile`, `al-explorer package`, and
  `al-explorer pack-native --project <dir> --out <path>` (verified native build). Add `--validate`
  for the Microsoft compatibility gate and global `--json` for machine-readable success metadata
  and full diagnostics. Validation failure exits non-zero and writes no `.app`. With `--validate`
  the JSON holds `microsoftSourceCompiled` (`alc` compiled the source without errors) and
  `microsoftPackageComparison`: `compared` lists the parts (`entries`, `manifest`, `symbols`, `files`),
  `equal` is the result, and each entry of `differences` has `part`, `path`, `native` and
  `microsoft`. A difference does not change the exit code. The comparison ignores values that change
  with each build: the build time and the compiler version. `alc` compiles a temporary copy of the
  project. Its diagnostics name the files of the project with their absolute path, in the text and
  in the JSON. A file outside the copy keeps its path.
- **LSP:** the `al.compile` execute command.
- **MCP:** `al_build` is the named compile alias. The other shared build dispatcher methods, including
  `package`, are available through `al_call`.
- **Backend:** `al-explorer compile` (alias `build`) uses `alc` when the toolchain is found. Set
  `al.useOfficialCompiler: true` to require `alc` or `false` to force the native emitter.

## Compatibility boundaries

- Native verification is wired into every native build surface and invalid projects cannot replace
  the last good artifact.
- Microsoft-wide expression type inference/overload selection, path-sensitive control-flow
  reachability, source-free package event binding, and analyzer policy remain compatibility checks. Native and authoritative
  diagnostics remain distinguishable.
- XLIFF trans-unit IDs/order, metadata, and the measured extension-field/control extraction shape
  are locked to the current `alc` oracle. Base-app control/property/page-customization bindings,
  navigation name defaults/translation keys, images, resources and report layouts have
  focused differential coverage. `DocComments.xml` is emitted and covered by current fixtures.
- Compile-capable paths share one `BuildRequest`, compiler-setting conversion,
  cancellation/timeout policy, exact configured dependency package selection,
  structured result, and atomic artifact handoff. Workspace-only graph
  diagnostics remain at the LSP/daemon transport boundary because those
  processes own the live workspace index.
- Business Central tenant publish/install/runtime behaviour is validated by
  the strict `make live-bc-contracts` profile. Missing inputs are unavailable
  (exit 2), not a skipped pass, and tenant behavior cannot be inferred from an
  offline package comparison.
