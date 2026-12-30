# Settings Reference

Settings for the AL extension and `al-lsp`.
[`examples/zed-settings.jsonc`](../../examples/zed-settings.jsonc) is a template to copy.

Settings live under `lsp.al-lsp.settings` in Zed's `settings.json` (or `.zed/settings.json`). Keys may
be flat, dotted (`"al.enableCodeAnalysis"`, recommended), or nested under an `"al"` object. When
one key is set in several shapes, the flat key wins, then the dotted key, then the nested `<key>`,
then the nested `al.<key>`, whatever their order in the file. The
machine-readable schema is [`schemas/settings.json`](../../schemas/settings.json), and a repository
test checks that it lists the keys the server reads.

Status: ✅ honored. 🟡 honored, partial. ⛔ parsed but inert.

🔒 marks a setting that needs project trust when it comes from the repository's own
`.vscode/settings.json` or `.zed/settings.json`. Written in your user settings it applies
without trust. Written in the clone it is dropped, with one message naming it, until you run
`al-explorer trust` on that project. See [project trust](../features/project-trust.md).

## Semantic analysis

| Setting | Type | Default | Status |
| --- | --- | --- | --- |
| `al.enableCodeAnalysis` | boolean | `true` | ✅ gates the .NET CodeAnalysis bridge |
| `al.backgroundCodeAnalysis` | boolean | `true` | ✅ |
| `al.diagnosticsScope` | `project`\|`openFiles` | `project` | ✅ `project` includes unopened files and sends only changed reports. Continuous background analysis rechecks callers 1.5 seconds after the last declaration change. With built-in analyzers you can keep typing inside the procedure. Restoring or discarding unsaved tabs uses a shorter 120 ms delay. |
| `al.diagnosticsTrigger` | `continuous`\|`onSave` | `continuous` | ✅ `continuous` checks local syntax after 120 ms and starts compiler checks after 400 ms of inactivity. `onSave` defers edit checks until you save. |
| `al.codeAnalyzers` | string[] | unset: `["CodeCop","PerTenantExtensionCop","UICop"]`, or `["CodeCop","AppSourceCop","UICop"]` for an AppSource project (`AppSourceCop.json` in the project root, or every `app.json` ID range inside 1,000,000 to 74,999,999) | ✅ (incl. 3rd-party DLL paths), 🔒 entries that are not built-in tokens. A list you set always wins, `[]` runs none. Microsoft's VS Code extension has no default and runs no analyzer unless you list it |
| `al.enableExternalRulesets` | boolean | `false` | ✅ official `alc` backend only |
| `al.ruleSetPath` | string\|null | `null` | ✅ official `alc` backend only, 🔒 outside the project |
| `al.assemblyProbingPaths` | string[] | `[]` | ✅ official `alc` backend, and the custom analyzer search for both backends, 🔒 |
| `al.outputAnalyzerStatistics` | boolean | `false` | ⛔ read so a shared `.vscode/settings.json` still loads. A VS Code language server option, `alc` has no switch for it (it answers AL1009), so it changes nothing here |

## Editor features

| Setting | Type | Default | Status |
| --- | --- | --- | --- |
| `al.enableCodeActions` | boolean | `true` | ✅ |
| `al.inlayHints.parameterNames` | boolean | `true` | ✅ |
| `al.inlayHints.returnTypes` | boolean | `false` | ✅ |

## Formatting

These apply to LSP document and range formatting in the editor, on top of the editor's `tabSize`
and `insertSpaces`. `al-explorer format` reads `.alformat.json` in the project root instead, which
takes the same four keys plus `tabSize`, `insertSpaces` and `keywordCasing` (`preserve`, `lower`, `upper`).
`keywordCasing` folds keyword tokens chosen by syntax tree node, so identifiers and type names such as
`Code`, `Date`, `Text` and `Record` stay as written, while `field`, `fields`, `begin` and `procedure` are
folded. The editor has no
setting for it.

| Setting | Type | Default | Status |
| --- | --- | --- | --- |
| `al.formatting.blankLinesBetweenProcedures` | `preserve`\|`one`\|`two` | `preserve` | ✅ |
| `al.formatting.maxLineLength` | integer | `0` (no wrapping) | ✅ wraps long single-line object properties such as `Permissions` at top-level commas only, not code, signatures or expressions |
| `al.formatting.braceStyle` | `sameLine`\|`nextLine` | `nextLine` | ✅ `nextLine` moves a `{` that ends a header line onto its own line, `sameLine` merges it up. Affects `{` only, never `begin` |
| `al.formatting.sortProperties` | boolean | `false` | ✅ sorts contiguous object-level property runs |

## Native lint

| Setting | Type | Default | Status |
| --- | --- | --- | --- |
| `al.enableNativeLint` | boolean | `true` | ✅ file, project-semantic, transaction, obsolete, and architecture rules |
| `al.nativeLintRules` | object | `{}` | ✅ per-rule override, for example `{ "AL-NL005": false }` |

## Symbols & packages

| Setting | Type | Default | Status |
| --- | --- | --- | --- |
| `al.packageCachePath` | string\|null | `null` (→ `<project>/.alpackages/`) | ✅, 🔒 outside the project |
| `al.appLocalFolderPaths` | string[] | `[]` | ✅, 🔒 outside the project |
| `al.nugetFeeds` | object[] `{name,url}` | `[]` | ✅, 🔒 |
| `al.useOnlyCustomFeeds` | boolean | `false` | ✅, 🔒 |
| `al.symbolsCountryRegion` | string\|null | `null` | ✅ |

## Compiler

| Setting | Type | Default | Status |
| --- | --- | --- | --- |
| `al.compilationOptions` | string[] | `[]` | ✅ official `alc` backend only, 🔒. A repository entry that names a file alc loads from (`/analyzer:`, `/assemblyprobingpaths:`, `/ruleset:`, `/packagecachepath:`, an `@` response file) keeps the project from being trusted |
| `al.incrementalBuild` | boolean | `false` | ⛔ read so a shared `.vscode/settings.json` still loads. A VS Code language server option, `alc` has no incremental switch (it answers AL1009), so it changes nothing here |
| `al.useOfficialCompiler` | boolean\|null | unset (auto) | ✅ three states. Unset builds with Microsoft's `dotnet alc` when the toolchain is found and with the native emitter otherwise. `true` requires `alc` and fails without a toolchain. `false` forces the native emitter, whose known differences from `alc` are in `Docs/current-limitations.md` |
| `al.dotnetPath` | string\|null | `null` | ✅ the `dotnet` executable for every .NET and `alc` process the toolchain spawns, the setting form of `AL_DOTNET_PATH`, 🔒. A path inside the project is dropped by the extension for the language server and the debug adapter. An `AL_DOTNET_PATH` that reaches al-lsp and names a program inside the project, or reached through a link written inside it, is checked again before each spawn |

## Tests

| Setting | Type | Default | Status |
| --- | --- | --- | --- |
| `al.runLiveTests` | boolean | `false` | ✅ the Run Test code lens runs a test that needs Business Central on the server of the first launch configuration, 🔒. Off, the lens reports such a test as skipped. A Production environment is refused either way. The CLI uses `--live` instead |

## Resource limits & escape hatches

| Setting | Type | Default | Status |
| --- | --- | --- | --- |
| `al.maxDocumentSizeBytes` | integer\|null | `null` | ✅ |
| `al.indexThreads` | integer\|null | `null` (half the cores, at least 2, at most 4) | ✅ threads that build symbol indexes (Base Application and other `.app` packages). They run at nice 10 so the editor keeps the other cores. A change applies to the next index build |
| `al.useOfficialLsp` | boolean | `false` | 🟡 run altool `launchlspserver` instead of al-lsp (ALTool v17+). Hover, definition, references, rename, formatting and completion only. See [language-server](../features/language-server.md#microsoft-comparison) |
| `al.useOfficialDap` | boolean | `false` | ✅ use Microsoft `EditorServices.Host` (extension-side toggle) |

> `al.useOfficialLsp` / `al.useOfficialDap` are extension-side launch toggles (resolved in
> `src/settings.rs`), stripped before settings are forwarded to the server. They are read from
> `lsp.al-lsp.settings` only. Written in `initialization_options` they have no effect.

## Environment variables

For CI, custom templates, and troubleshooting: `AL_TOOL_PATH`, `AL_DOTNET_PATH`,
`AL_TEMPLATES_DIR`, `AL_COMPILE_TIMEOUT_SECS`, `AL_LOG_FILE_LEVEL`, `AL_LSP_ALLOW_HTTP_FEED`,
`AL_EDITOR_SERVICES_PATH`, `AL_BRIDGE_DIR`, `AL_ERROR_CODES_LIVE`, `AL_DAP_CAPTURE` (a file that receives
every debug adapter message, variable values included, created readable by the owner only),
`AL_OAUTH_DISABLE_KEYRING`, `AL_LSP_CACHE_DIR` (the al-lsp cache directory, default `<user cache dir>/al-lsp`), and `AL_EXPLORER_PATH` (the `al-explorer` that
`experimental/runnables` answers name, by default the one beside `al-lsp`).

Daemon and client:

- `AL_REQUEST_TIMEOUT_MS`: per-request deadline for `al-explorer` and other daemon clients
  (default 30000). `--timeout-ms` overrides it for one command. Either one also bounds the whole
  connect, a daemon start included.
- `AL_DAEMON_START_TIMEOUT_MS`: how long a daemon that a client starts gets to open its endpoint
  (default 30000). At the end of it the client stops the daemon, so the next command starts a
  new one.
- `AL_DAEMON_IDLE_SECS`: how long an idle daemon stays up (default 1800, `0` keeps it running).
- `AL_ALLOW_MISMATCHED_DAEMON=1`: keep using a running daemon built from other code instead of
  replacing it.
- `AL_ALLOW_INSECURE_BC_HTTP=1`: allow credentials to a non-loopback Business Central server over
  `http`. See [project trust](../features/project-trust.md).

Sign-in client: the default client id is the AL extension's `41839ce3-4041-4bac-8c17-0941f25d7aaf`
(CloudHttpClientFactory.cs:228). Override it the way the AL extension does, with the workspace setting
`al.entraIdAuthentication` in `.vscode/settings.json` (keys `endpoint`, `clientId`, `redirectionUri`,
`scope`). Microsoft reads that setting, not a launch.json property. An `entraIdAuthentication` block inside a
launch configuration is also read and wins per field for that configuration's tenant. Only these Microsoft
authority hosts are accepted for `endpoint`, over https with no port, user info, path, query or fragment:
`login.microsoftonline.com`, `login.microsoftonline.us` and `login.partner.microsoftonline.cn`. A redirect to
another origin is refused. `redirectionUri` is read and not sent, because the interactive flow uses
`http://localhost` and the device code flow has no redirect. `BC_CLIENT_ID` overrides the client id from both.
A tenant policy that blocks the AL client needs one of these overrides. Before an interactive sign-in, a
refresh token for the same client id and a GUID tenant is taken from the AL extension's
`~/.local/share/Microsoft/BusinessCentral/DevTools/TokenCacheUnprotected.dat` (read only, never written).
The protected `TokenCache.dat` is not read.

Headless sign-in: on Linux with neither `DISPLAY` nor `WAYLAND_DISPLAY` set (SSH, CI), sign-in skips the
browser and prints the device code line to stderr straight away. `al-explorer authenticate login
--device-code` asks for the device code on any host.

BC credentials (secrets, prefer OAuth/keyring): `BC_CLIENT_ID`, canonical `BC_ACCESS_TOKEN`
(`BC_TOKEN` is a compatibility alias), and `BC_USERNAME`/`BC_PASSWORD`. When both bearer-token
variables are set they must match. A blank, non-UTF-8, or conflicting override is rejected before
network access. A token whose `tid` claim names another tenant than the request's tenant GUID is
refused before network access too, with both tenant ids in the message. The check covers a token
from these variables and a token the CLI or an MCP client sends with a `debug` or `snapshot`
request. The claim is read without a signature check. A token that is not a JWT, or a tenant given
as `common` or a domain name, is sent unchecked. The editor debug adapter applies the same check. A
token from the sign-in cache is stored per tenant and used only for the tenant it was stored for.

## Recommended settings prompt

After the workspace is ready, the server asks "Apply recommended AL development settings? (Updates Zed
settings.json)" with Yes and No (`window/showMessageRequest`). It is skipped when the sentinel file
`<user data dir>/al-lsp/.settings-prompt-shown` exists (`$XDG_DATA_HOME`, else `~/.local/share`), or when
Zed's `settings.json` already holds `lsp.al-lsp` and a `languages.AL.language_servers` list containing
`al-lsp`. Any answer, including a dismissed notification, writes the sentinel, so the prompt appears once per
machine. Delete the file to see it again. A request that fails to reach the client leaves no sentinel.

Yes adds those of these values that Zed's `settings.json` does not set yet (the command `al.applyRecommendedSettings` does the same). A value the user has set stays, and the message names the keys added and the keys kept:

- `lsp.al-lsp.settings`: `al.enableCodeAnalysis` true, `al.backgroundCodeAnalysis` true,
  `al.diagnosticsScope` `project`, `al.diagnosticsTrigger` `continuous`, `al.codeAnalyzers`
  `["CodeCop", "AppSourceCop", "UICop", "PerTenantCop"]`, `al.enableNativeLint` true,
  `al.enableCodeActions` true, `al.inlayHints.parameterNames` true.
- `languages.AL`: `document_symbols` `on`, `document_folding_ranges` `on`, `completions.words` `fallback`,
  `debuggers` `["al"]`, `language_servers` `["al-lsp"]`, `semantic_tokens` `combined`, `colorize_brackets`
  true, `inlay_hints.enabled` true.

The one change to a value the user set is `languages.AL.language_servers`: a list without `al-lsp` gets
`al-lsp` put first, and the user's other servers follow in their order. The file is parsed with comments
removed and written back with `serde_json::to_string_pretty`, so the new file has no comments. The old file
is copied byte for byte to `settings.json.bak` with the same file mode. A later apply keeps that first
`settings.json.bak`. When the file changed after it, the apply first copies the file to
`settings.json.<yyyymmdd-hhmmss>.bak` (UTC) and names that copy in its message. The five newest dated copies
are kept. A `settings.json` that is a symbolic
link is written at its target, and the link stays. A file that does not parse is left as it is. The editor end to end harness pre-creates the sentinel
(`drive.sh --no-settings-prompt`) so the prompt does not cover screenshots.

## Project-file schemas

Associate `schemas/{app,ruleset,alarch,appsourcecop,migration}.json` with Zed's bundled JSON LS via
`json.schemas` for completion and validation on every Zed release channel. See
[language-assets](../features/language-assets.md).
