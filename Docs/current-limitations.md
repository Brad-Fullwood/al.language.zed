# Current Limitations

This page lists confirmed compatibility and external-service boundaries in the
current implementation. The native surface can refuse an operation or route
it to the Microsoft or live Business Central backend. Some differences pass
silently. For example, the native build accepted 320 of the 2,754 conversion
pairs that `alc` refused in the December review. Release status by revision is in the
[Completion Evidence Ledger](./gaps-and-future-work.md#release-v051-and-the-next-candidate),
and maintenance invariants in [ROADMAP.md](../ROADMAP.md).

## Compiler and semantic analysis

- Native builds (`pack-native`, and the daemon build with `al.useOfficialCompiler: false` or no
  toolchain) check syntax, project configuration, dependencies, object and member declarations,
  name binding, transaction rules and package integrity. One check of procedure and trigger bodies
  in `crates/al-emit/src/type_check.rs` serves both paths and reports under `alc`'s codes:
  - AL0121, AL0123 and AL0155: a local, return value or global name declared twice, in any case.
  - AL0134 and AL0185: a type name that is not an AL type, and an object that no source or loaded
    package declares.
  - AL0122 covers assignments, return values and conditions when the verifier can
    infer the types and rule out an implicit conversion. It checks simple types and
    some complex pairs, such as assigning a JsonToken to a JsonObject or an
    OutStream to an InStream. An unknown conversion gives no AL0122.
  - AL0126, AL0135, AL0133 and AL0130: a call to a procedure of the project with too few
    arguments, no overload for the argument count, an argument of the wrong type, or a `var`
    argument that is not a variable. For a single known signature, AL0133 also checks
    complex arguments such as JSON variables and typed lists. For local overloads
    with known by-value scalar conversions, AL0133 reports when no candidate of
    the right arity accepts the arguments. AL0196 covers a narrow tie between
    two viable overloads with reversed numeric parameter types and identical
    argument expressions that exactly match one of those types. The verifier accepts
    conversions between Record and RecordRef by value from runtime 16. The same
    conversion is invalid for a `var` parameter.
  - AL0137, AL0139, AL0173, and AL0118 or AL0873 for `continue`: `break` or `continue` outside a
    loop, `exit` with a value in a procedure without a return type, `not` on a type that is not
    Boolean or a number, and `continue` before runtime 15.
- A native result is one of three. A proven error fails the build. Advice (ALN2203, ALN2204,
  ALN2209, ALN2210) is a warning and the package is written. A name that a dependency not loaded at
  the version `app.json` asks for could declare is the information ALN2005: the build is written
  and the result says that the project's symbols are incomplete.
- An expression whose type is not known gives no diagnostic: a field reached through a
  `with` or a misread `for Rec.Field := ...` header, a member of a package object, a platform
  function outside the list in `crates/al-emit/src/binding.rs`, or an argument whose object
  type is unresolved. Names inside a table extension are not checked, because the base
  table's globals are in scope there. General overload resolution, other complex conversions,
  path-sensitive control flow and analyzer rules are left to `alc`. A clean native build does not
  prove that `alc` accepts the project.
- The corpus test `crates/al-emit/tests/corpus_native_checks.rs` runs the body checks over the
  BCApps and ALAppExtensions apps and fails on any of these codes. On 419 W1 apps (24505 files)
  with the Microsoft 29.0 packages it finds none. Apps under a country folder build on that
  country's Base Application, so they are left out unless `AL_CORPUS_COUNTRIES` is set. With them
  (855 apps) 48 files give 160 AL0132 and AL0185 errors, all on country objects and fields that
  the W1 packages do not declare.
- Exact CodeCop, AppSourceCop, UICop, and PerTenantCop compatibility requires the
  optional Microsoft CodeAnalysis bridge or official compiler.
- A dependency `.app` package that embeds no AL source exposes declarations but
  not executable bodies, so call-graph analysis does not infer side effects it
  cannot observe there. Embedded source is indexed and joins the call graph.
- External rulesets, probing paths and extra compiler options apply to the
  official `alc` backend. They do not change the native emitter or in-process
  semantic bridge. Analyzer statistics and incremental mode are read from
  `.vscode/settings.json` and not passed to `alc`, which has no such switch.

## Language services and symbols

- Workspace diagnostics provide native syntax results for all indexed files and
  semantic bridge diagnostics for open documents. Semantic analysis of every
  unopened file is not enabled by default.
- The CLI can search one dependency with `--include-package <name>` on
  `references`, `dead-code` and `field-journey`. All three default to local source.
  Field Journey requires a single matching package with complete embedded AL
  source. Package results support text and JSON only. Dynamic `RecordRef.Field`
  lookups remain local. The Field Journey code action reads the saved project
  and optionally one named dependency. Save the selected file first. Rename
  and highlights stay within the workspace. Generated outlines cannot establish
  uses or call sites.
- Package navigation distinguishes workspace source, extractable embedded source,
  generated public-API outlines, and identity-only metadata. Generated outlines
  are not original package source, and extraction failures are reported as the
  fallback representation actually returned.

## Native test runtime

- Local execution supports pure logic, a bounded workspace-record subset, table
  triggers and procedures, and workspace event subscribers. In the local interpreter,
  `Destination.Copy(Source, true)` shares rows between temporary records of the same
  table while keeping filters and cursors independent. The server replay fixture
  covers ordinary `Copy` only. Transactions,
  permissions, locking, `RecordRef`/`FieldRef`, package-only table schemas, manual
  event subscriptions, UI, HTTP, reports, sessions, and other platform behavior
  route to `liveBc`, where they are skipped unless live execution is enabled. A timed-out method can still finish on BC.
- Routing remains conservative, but production classification now walks resolved syntax bodies
  across the transitive call/event graph and includes lifecycle, configured handlers, and
  codeunit-shared state. The enforced runtime capability boundary still prevents a missed record
  operation from silently running with the wrong permissions.
- Local tests execute initialize/cleanup plus deterministic Message, Confirm, StrMenu, and Hyperlink
  handlers. Handler classes needing real page/report/notification/client state still route to live
  Business Central.
- Dynamic coverage records statements, IF sides, individual CASE arms, loop
  entry/natural-exit paths, and condition-level MC/DC for compound
  IF/WHILE/REPEAT decisions. MC/DC vectors come from the original evaluation,
  so coverage does not repeat calls or alter runtime semantics.
- Text ordering follows the captured English examples for letters, accents and
  case. Other locales and the full SQL collation are unverified. Date filters
  use US English. Filter expressions allow up to 64 nested groups.
- In the interpreter, an interface variable and its assigned codeunit share the same state.
  Clearing the interface removes its reference. Overload selection uses the declared
  type of the argument, including interface parameters and return values. Competing
  implicit interface conversions can be ambiguous. The interpreter reports those as
  unsupported instead of guessing. The interpreter cannot call an empty
  interface or handle enum implementations, arrays of interfaces or the `is` operator.
  The test router sends tests that call through an interface to Business Central.
- Record marks belong to one variable. `Copy` requires the same table and
  accepts an optional Boolean. Setting it to true requires two temporary records.
  `TransferFields` accepts persistent and temporary records of the same table.
  Pass `false` as the second argument to keep the destination primary key.
  Cross-table transfers and the third argument remain unsupported.
- AL the local runtime does not implement fails the test with a message that starts
  `Not supported by the local runtime:`, and `asserterror` does not catch it. This covers a
  JSONPath step the runtime does not follow, `CalcDate` terms such as `<1WD>`, `<CWD>`,
  `<D10>` and `<W3>`, a TableRelation check the runtime cannot make, a Dictionary key type it does
  not support, a call to an object or procedure the workspace does not declare, and an enum no
  workspace object declares. A date formula Business Central refuses (`<CX>`, `<1X>`) raises its
  catchable error.
- A duplicate plain Insert statement on a persistent table with no insert
  subscribers raises on the next database call on that table, at the end of
  an enclosing asserterror or at test completion. Insert with a Boolean
  result still returns false immediately. No SQL transaction is simulated.
- Record errors of Get, Insert, Modify, Delete, Rename, the Find methods, TestField, FieldError
  and the TableRelation check of Validate give the server text, with the table and field
  captions and the key values. Each error a server row pins carries the code `GetLastErrorCode`
  gives on the server. `GetLastErrorCode` after an error whose code no server row pins is not run
  locally.
- The builtin replay uses platform 29.1.57326.58624, language 1033 and UTC.
  [Open cases](../crates/al-runtime/tests/fixtures/builtins_open.txt) distinguish
  differing results, unsupported operations and methods without a direct server row.
  Changing the session language remains unsupported. Duration format 2
  recognises only positive values made up of one hour, two or more minutes,
  or both. Other components and counts give an unsupported result.
  `CalcDate` and `Evaluate` on a DateFormula support `WD1` through `WD7`.
  A positive term selects the next matching weekday and a negative term the
  previous one, even when the starting date falls on that weekday. JsonValue.AsDate
  accepts XML dates. Other JSON date forms are reported as unsupported.
- Calls nest at most 512 deep, where Business Central reaches about 990. Statements and
  expressions nest at most 2560 levels each, counted over the whole call chain, which a procedure
  with a few nested blocks reaches after about 360 calls. Past either limit the test fails with
  the `Not supported by the local runtime:` error.
- `test-snapshot capture` and `replay` execute tests on BC and require a matching published app. `validate` and `diff` work offline.
- The native runtime formats and reads text as a server session in language 1033 (English, United
  States) does: `Format` gives a Date as `MM/DD/YY` and a Time as ` 1:30:01 PM`, and `Evaluate`
  reads those forms. A test that asserts on such text for another language passes on a server
  in that language and fails in the native run.
- The local runtime reads an object's procedures once per test and again when the file changes. A call
  still costs more in a larger object: 10,000 calls of one small procedure took 0.17 s in a codeunit
  with 2 procedures and 0.64 s in one with 402. A call of a table procedure or trigger reads the
  table's declarations again every time.

## Debugging and Business Central

- Business Central remains authoritative for runtime behavior. DAP support covers
  launch/attach, publish, breakpoints, stack, scopes, variables, evaluate,
  stepping, and disconnect. Wire-contract tests cover the supported method
  family. Deployment against a specific BC service tier is a live-environment
  integration profile. `make live-bc-contracts` is that strict profile:
  absent tenant/environment/version/token inputs report `UNAVAILABLE` with exit
  2, while the repository fixture must pass publish, the live DAP control loop
  (attach, breakpoint verification, stack, evaluation, step, continue and
  disconnect), snapshot debugging, profiling and the symbol download. The
  live steps also check test outcomes, a test breakpoint and both replay outcomes. The profile
  ends with a count of the steps passed, skipped and failed, and a skipped step
  is no evidence that the step works. A complete caller-supplied project
  contract remains available for app-specific validation.
- `debug start` from the CLI and the `al_debug` MCP tool runs in launch style and waits for the
  next Web client session. It has no attach, so a request with `breakOnNext` or `sessionId` is
  refused. A project configuration that asks for an attach, a snapshot capture or replay, a
  `sessionId` or a `breakOnNext` other than `WebClient` is refused too, before a sign-in or a change
  to the retained session. Start those from the editor's debug panel or through `al-lsp --dap`.
- Native `.app` output matches `alc` on the measured fixtures: entry names, manifest, symbol file,
  documentation, translations and resources. `crates/al-emit/tests/fixtures/package` is a project
  with its `alc` package, and the ignored tests in `emit_differential.rs` build more projects with
  both. Builds use `alc` by default when the toolchain is found, so the limits below apply to the
  native fallback and to `al.useOfficialCompiler: false`. `pack-native --validate` compares the
  native package of a project with the one `alc` writes and names the differences. Known ones:
  - Page extension layout moves copy controls in the requested order and resolve
    anchor spelling from the project or a single matching declared dependency.
    Without unambiguous symbols the emitter keeps the source anchor spelling
    and omits unresolved controls. Like `alc` 18.1, the emitter omits action
    moves from `ActionChanges`. Other action changes use the base page’s
    declared anchor spelling when its action tree is available.
  - Enum extensions use the declared interface order of an unambiguous dependency
    enum, including zeroes for missing implementations. Missing or ambiguous
    base metadata leaves implementations in source order.
  - Report extensions use dependency symbols for column types and data item nesting.
    Duplicate report or data item names prevent anchor resolution. Ambiguous table names
    prevent field type inference.
  - The control add-in type of another app has no public key token.
  - The source files are in name order. `alc` writes them in the order the folder returns.
  - `alc` writes a permission set with documentation twice in `DocComments.xml`, native once.
  - Captions in an unknown `...ML` language code are left out.
  - With `TranslationFile`, `GenerateCaptions` adds missing captions to the packaged
    `.g.xlf` for tables, pages, reports, queries, XMLports, page actions and action
    groups. It also derives missing option captions from table field members.
    Projects containing object kinds outside the tested set (these five object
    kinds plus enums and codeunits) still get warning `ALN0109`.
  - The features `AllTranslationItems`, `LcgTranslationFile` and
    `TranslationsWithNamespaces` change the translation files of `alc` and not the native ones. The
    build names the feature in the warning `ALN0109`.
  - Some resource folders `alc` accepts are refused with `ALN0108`: a link to a folder, a path that
    leaves the project, and names `alc` writes wrongly. The list is in
    `Docs/features/native-app-emitter.md`.
  - A native build writes `Translations/<app>.g.xlf` in the package only. `alc` also writes it to
    the project folder, as `xlf generate` does.
  - Captions of report layouts are left out, as `alc` does.
  - Native builds do not check whether a locale name exists (AL1036) or
    replace placeholders from `Directory.App.Props.json`. The [manifest checks](reference/cli-commands.md#native-manifest-checks)
    cover duplicate properties and comments.
- The grammar reads one name per global label declaration. `T1, T2: Label 'text';` compiles with
  `alc` and is a syntax error here.
- `publish` refuses a package the native emitter would build unless the caller passes
  `--allow-unverified-native` (daemon parameter `allowUnverifiedNative`). The first publish step
  names the compiler and the native verification level, and the result carries `compiler` and
  `verificationLevel`. A debug launch has the same rule with the configuration field
  `allowUnverifiedNative`, so a launch without the AL toolchain stops until the field is true.
- Snapshot sessions: commands on one debugging context take turns through a lock
  file `.<context>.lock` in the session store, which stays after the command.
  On Windows the output folder of `snapshot finish` is checked and written by
  path. On Linux and macOS it is opened from the project root without following
  a link and written relative to that open folder, so a folder renamed or
  replaced on its path during the finish does not redirect the zip. Windows
  does not have that protection.
- `snapshot status` and `snapshot finish --context <id>` for a context the store
  does not hold use the project's debug configuration and send no affinity
  cookie. Whether a cloud gateway then routes the request to the server node
  that holds the session was not tested against Business Central.

## Translation and generated assets

- XLIFF refresh refuses to compare foreign source markup or placeholders
  without an unprefixed `equiv-text`. A namespaced attribute with the same
  local name cannot supply the placeholder text.
- XLIFF suggestions use exact and fuzzy translation-memory matches followed by
  symbol-name suggestions. No machine-translation provider is bundled.
- Full grammar generation requires an installed Microsoft AL extension and the
  tree-sitter CLI. `make language` only regenerates the Zed language package. It
  does not regenerate grammar data or themes.
- The external grammar corpus is a measured compatibility suite, not proof that
  every parsed file has correct semantics. Focused fixtures remain required for
  grammar changes.

## Zed worktree settings and executable paths

- `lsp."al-lsp".binary.path` chooses which program Zed runs and
  `lsp."al-lsp".binary.arguments` gives it a command line. `al.dotnetPath`
  becomes the `AL_DOTNET_PATH` entry that decides which `dotnet` the toolchain
  spawns. All three can be written in a project's `.zed/settings.json`, which
  ships inside a clone.
- Zed itself gates this from v0.218.2-pre: an untrusted worktree starts in
  Restricted Mode, where `.zed/settings.json` is not parsed and no language
  server is spawned. See
  [Worktree Trust](https://zed.dev/docs/worktree-trust) and advisory
  [GHSA-29cp-2hmh-hcxj](https://github.com/zed-industries/zed/security/advisories/GHSA-29cp-2hmh-hcxj),
  which covers every version up to and including stable v0.217.2.
- The extension cannot tell a user-level value from a worktree one.
  `LspSettings::for_worktree` returns them already merged, and
  `zed_extension_api` 0.7 keeps the location-taking `wit::get_settings` private,
  so no public API asks for the user-level value alone. It also cannot read
  `trusted-projects.json`: it runs in Zed's WASM sandbox with no filesystem and
  no process. And `binary.path` decides whether al-lsp runs at all, so al-lsp
  cannot be the one to refuse it.
- So the extension ignores `binary.path`, `binary.arguments` and the debug
  adapter path outright, whoever wrote them. al-lsp is chosen by the extension:
  the managed `dev/al-lsp` copy that `make install` writes, then the session
  cache, then the release tagged with the extension's version. The arguments
  come from `al.useOfficialLsp`: `false` runs `al-lsp --stdio`, and `true` runs
  `al-lsp --official-lsp`, which needs ALTool v17 or later. Without the
  toolchain, `--official-lsp` prints an error and exits with status 1. A
  repository cannot choose other arguments.
  `settings::resolve_server_launch` is the decision, and
  `settings_test::settings_cannot_choose_the_language_server_program_or_its_arguments`
  is the test.
- `binary.env` never reaches the extension: `zed_extension_api` 0.7's
  `BinarySettings` carries `path` and `arguments` only. It is in the trust
  digest anyway, so a newer API that exposes it does not silently widen an
  existing record.
- To run a specific `al-lsp` build, run `make install`: it copies the build to
  `dev/` in the extension's work directory, which the extension reads first. `al-lsp`
  on `PATH` is not consulted. A `binary.path` in user settings no longer chooses
  it, which is the cost of the rule.
- `dotnetPath` is different, because al-lsp is already running when it matters,
  and al-lsp can read the repository's files. The language server and debug
  adapter routes filter by location: a relative path, or an absolute path
  under the worktree root, is not used (`settings::child_dotnet_path`,
  called in `language_server_command` and `src/dap.rs`). The AL Tools context
  server reads its own `al.dotnetPath` setting, and a `Project` has no root path
  to filter against, so al-lsp's check covers that route. The trust digest
  includes `context_servers.al-tools.settings`, so a trusted project that sets
  it there asks for trust once more after upgrading to v0.5.0. al-lsp runs its
  own check in its language server, DAP and MCP modes. It drops an `AL_DOTNET_PATH` that this
  project's settings supplied unless the project is trusted, and the process
  then falls back to `dotnet` from `PATH`. See
  [project trust](features/project-trust.md).
- The language server's `dotnetPath` filter compares the path and the worktree
  root as component lists, so `.`, `..` and repeated separators cannot spell the
  same program in a way the comparison misses, and a Windows path is matched
  without regard to case. What it cannot see is a symlink: the extension is a
  WASM module with no filesystem API, so a path that reaches inside the worktree
  through a symlinked ancestor is accepted there. al-lsp's own check resolves
  symlinks, which covers `AL_DOTNET_PATH`.
- The consequence for a legitimate setup: `al.dotnetPath` in
  `lsp."al-lsp".settings` that names a `dotnet` inside the project is not used
  by the language server or the debug adapter, trusted or not. Use a `dotnet`
  outside the project.
- The `al-tools` context server's own `al.dotnetPath` reaches al-lsp, which uses
  it in a trusted project, so a trusted project can run a different `dotnet` for
  MCP than for the language server. The extension cannot filter that route,
  because a `Project` has no root path.

## Daemon endpoint

- The endpoint path is derived from the project path, so it is guessable. A
  process that binds it first can stop the CLI from reaching the daemon: it
  receives the handshake and nothing after it. It does not receive requests or
  Business Central credentials, because the client sends nothing until the
  daemon answers a nonce with an HMAC keyed by this user's `handshake.key`, and
  that process cannot read the key.
- On Unix the client checks before it sends: every existing ancestor of the
  endpoint's directory must be owned by this user, or by root and not writable
  by anyone else without the sticky bit. The endpoint must be a socket and not
  a symlink. And the peer's uid, read from the kernel with `SO_PEERCRED` (or
  `getpeereid`), must be this user's. The daemon runs the same directory check
  before it creates the socket. `al_protocol::endpoint` holds both.
- On Windows the endpoint is a named pipe, pipe names are a global namespace,
  and the kernel does not check who owns the name. The handshake proof is the
  only check there, and an endpoint that gives no proof is refused. Any local
  user who can guess the two FNV-1a hashes in the pipe name can take the name
  and so stop the CLI from reaching the daemon. See
  [daemon protocol](features/daemon-protocol.md).

## Releases

- `tree-sitter-al` is a separate owned repository whose Rust package is
  `tree-sitter-al-bc`. Its commit must be pushed and remotely reachable before
  the superproject gitlink and `extension.toml` revision are published.
- Publishable workspace libraries have independent semantic versions. The Zed
  extension, `al-lsp`, `al-explorer`, `extension.toml`, and corresponding
  lockfile product entries use the synchronized release version.
- The extension cannot check a downloaded archive against `checksums.txt`,
  because `zed_extension_api` 0.7's `download_file` extracts a `.tar.gz`/`.zip`
  and does not keep the archive, and the API has no way to unpack a local file.
  It checks the extracted `al-lsp`, `al-explorer` and every file under
  `bridge/` against the release's `binary-checksums.txt` instead, before either
  program is marked executable. A listing with no `bridge/` entry is refused.
  Each install uses its own `al-lsp-<tag>.partial-<nonce>` directory and renames it to
  `al-lsp-<tag>` only after every check passes.
  `checksums.txt` still covers the archives for a manual `sha256sum -c` of a
  hand-downloaded asset.
- The first launch in a session checks the files against the saved listing.
  Later launches in that session repeat the check if the listing, file names,
  sizes or modification times change. A process that can replace both the
  files and the local listing can defeat this check. A fresh download requires
  network access. Releases keep their original assets and fixes get a new tag.
- That check shows a download arrived intact. It does not show who produced it.
  The digests are fetched over the same TLS connection to the same GitHub
  release as the archive, and the extension holds no key. It catches a
  truncated or corrupted download, an
  archive replaced without its digest being updated, and a mismatch between what
  CI built and what the release carries. It does not catch anyone who can
  publish to the release: a stolen `GITHUB_TOKEN`, a compromised workflow or
  account takeover rewrites the archive and `binary-checksums.txt` together.
  The extension asks GitHub for the release tagged `v<extension version>`
  (`github_release_by_tag_name` in `src/lib.rs`), not the latest one. It
  verifies no signature.
- Authenticity is available outside the extension. `release.yml` attests every
  asset in `checksums.txt` with `actions/attest-build-provenance`, which signs a
  build-provenance statement through Sigstore against the workflow's own
  identity. Verify a downloaded asset with:

  ```bash
  gh attestation verify al-linux-x86_64.tar.gz --repo Brad-Fullwood/al.language.zed
  ```

  That says the bytes came out of this repository's release workflow, which a
  digest published beside them does not. `checksums.txt` includes
  `binary-checksums.txt`, so the file the extension verifies against is attested
  along with the archives and can be checked the same way. The check is manual:
  the extension cannot run it, and releases made before the attestation step
  have none.
- A release without a `binary-checksums.txt` asset is refused, and nothing from
  it is made executable. The extension only fetches the release tagged with its
  own version, and every release since v0.4.0 publishes the file.
