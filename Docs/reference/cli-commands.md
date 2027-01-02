# CLI Command Reference (`al-explorer`)

Every `al-explorer` subcommand. The global `--json` flag works on all of them (structured stdout,
errors as `{ "error": "…" }`). Run with no subcommand to open the TUI. See
[cli-and-tui](../features/cli-and-tui.md) for behavior and the TUI. This is the lookup table.

Other global flags, which work on every subcommand:

| Flag | Purpose |
| --- | --- |
| `--compact` | Print JSON on one line. Implies `--json`. Indentation was 43% of the bytes of the largest measured answer |
| `--limit N` | Return at most N rows from a list-returning command. The JSON result reports `total` and `truncated` |
| `--offset N` | Skip the first N rows, for reading past a truncated page |
| `--fields a,b,c` | Keep only these fields on each row |
| `--scope workspace\|packages\|all` | Which code `impact` (and `impact --table`), `entrypoints`, `intercept` and `graph` report on. The result reports `outOfScopeCount` |
| `--timeout-ms N` | Per-request deadline, overriding `AL_REQUEST_TIMEOUT_MS`. It also bounds the connect before the request, a daemon start included. A request that reaches it while the dependency source index is making progress or the call graph is building keeps waiting, up to 600 s from when it was sent |
| `--tenant GUID`, `--purpose TEXT` | The cloud tenant a command may connect to, and the customer issue for a customer tenant. See [project trust](../features/project-trust.md#tenant-registry-and---tenant) |
| `--ask-tenant` | Ask for both on the terminal when they are not on the command line. The editor tasks use it. Without a terminal the command refuses with exit code 3 |

The projection flags are the daemon's `limit`, `offset`, `fields` and `scope` parameters, described
in the [daemon method reference](./daemon-methods.md). A command that sets one of them itself keeps
its own value.

> `al-explorer` runs on Linux, macOS, and Windows. Most commands auto-start the daemon for the
> current project using the platform's local IPC transport.

Exit status is the same in human and `--json` modes. `0` means the requested check passed, `1`
means a request error or a completed check with blocking findings, and `75` is what `doctor`
returns while the daemon has not finished its first workspace and package load. Commands that
report findings, such as `metrics`, `dead-code`, `sql-scan`, `duplicates`, `arch-lint`, `breaking`,
`upgrade`, `audit-data`, and `permission-audit`, print their findings and exit non-zero.
`dead-code` exits 1 only when a finding has medium or high confidence. Low confidence findings
(symbols reached through reflection or other channels static analysis cannot see) are printed
and exit 0. A command line that does not parse, with a missing or a conflicting argument, exits 2
before the daemon is asked.

Daemon-backed commands use the same dispatcher as MCP and checkout-local contributor tasks. From
MCP, call the corresponding daemon method through `al_call` with the same parameter object.
Frequently used workflows also have named aliases documented in the
[MCP tool reference](./mcp-tools.md).

A file argument outside the current project is read by the CLI and sent to the daemon as text, so
commands that only read a file (`parse`, `lint`, `metrics`, `symbols`, `hover`, `folding`,
`tokens`, `definition`, `references`) answer for any file you can read. Commands that rewrite a
file (`format`, `fix`, `sort-members`, `organize-files`, `rename`) refuse it and name the project
they are confined to. So do the commands that pass a path in another argument, such as
`event-source`, the `xlf` and `test-snapshot` commands, `test-run-all --junit-out`,
`test-mutate --files`, `profile analyze` and `snapshot finish --out` and `snapshot show`: the daemon reads
and writes paths only inside the project it has loaded. See
[daemon-methods](./daemon-methods.md#paths-and-the-project-boundary).

## Setup & diagnostics

| Command | Flags | Purpose |
| --- | --- | --- |
| `version` | | Print version |
| `setup` | | Check ALTool + .NET SDK. Print toolchain locations |
| `doctor` | | Green/red setup checklist + symbol/file counts |
| `diag` | | Workspace diagnostics (object counts, per-structure bytes, and the process's resident and peak memory) |
| `clear-cache` | | Delete the symbol index cache |
| `daemon-shutdown` | | Stop the existing daemon for this project without spawning one, returning only once its endpoint has stopped accepting (up to 20s). `--json` reports whether one was running |
| `init-debug` | | Scaffold `.zed/debug.json` |
| `trust` | `[PROJECT] --show --revoke`, `--yes --root <PATH> --digest <SHA256>` for a CI job with no terminal, with the digest `--show` printed | Let this project's own files supply settings that load code, run programs or receive Business Central credentials. See [project trust](../features/project-trust.md) |

## Symbols & objects

| Command | Args / flags | Purpose |
| --- | --- | --- |
| `search <query>` | global `--limit N` (20) | Fuzzy symbol search across packages + workspace |
| `object <type> <name>` | `--wait-for-members` | Look up object by kind + name, with members for workspace and package objects alike. A workspace object answers without members and with `partial: true` until the call graph is built, unless `--wait-for-members` is given |
| `by-id <type> <id>` | `--wait-for-members` | Look up object by kind + numeric id, with members, on the same terms as `object` |
| `source <name>` | `--kind <type>`, `--package <name>`, `--procedure <name>` or `--trigger <name>`, `--list-procedures` | Return the object's best available source: workspace source, embedded package source, a generated outline, or metadata only, in that order. Ambiguous names require kind/package selection. `--list-procedures` returns signatures and line ranges without bodies, and a wrong `--procedure` name lists the ones that exist |
| `location <name>` | `--kind <type>`, `--package <name>` | Print `path:line` for an object's declaration. A package object is materialised as a virtual `.al` file |
| `composed [<kind>] <name>` | `--name <name>` | Base object + all extensions merged. `--name` spells out a name that could be read as a kind |
| `packages` | | List loaded packages with version, publisher, object count, and embedded/outline/metadata-only source counts |
| `deps` | | Explicit + transitive dependencies |
| `deps-graph` | `--format json\|dot` | Dependency graph export |
| `events <name>` | | Event publishers matching name (+ subscriber counts) |
| `subscribers <event>` | | Subscribers of an event, from workspace source and from the AL source embedded in loaded packages |
| `event-source` | `--file <p> --line <n>` | Resolve publisher behind an `[EventSubscriber]` |
| `builtins` | | Built-in types + method counts. Needs the semantic bridge (`AlBridge.dll`, next to al-lsp or in `AL_BRIDGE_DIR`) and ALTool, and exits 1 with a message when no catalog loads |
| `rules` | | Registered native file, project-semantic, and transaction-stack lint rules |
| `error-codes` | | AL compiler error codes with severity and message format, sorted by code. Same need as `builtins`, and exits 1 when no catalog loads |
| `generate-completions <shell>` | | Generate shell completions for bash, zsh, fish, elvish, or PowerShell. `--json` returns `{ shell, script }` |

## LSP-style queries

| Command | Args | Purpose |
| --- | --- | --- |
| `hover <file> <line> <col>` | | Type/signature info at position |
| `definition <file> <line> <col>` | | Go-to-definition locations |
| `references <file> <line> <col>` | `--include-package "Base Application"` | Find workspace references. Optionally include read-only locations in one loaded dependency’s indexed AL source. Generated outlines and metadata supply no additional hits. |
| `signature <file> <line> <col>` | | Signature help |
| `completions <file> <line> <col>` | | Completions at position |
| `symbols <file>` | | Document outline |
| `folding <file>` | | Folding ranges |
| `tokens <file>` | | Semantic tokens |
| `parse <file>` | | Parse-tree stats (nodes, errors, time) |
| `rename <file> <line> <col> <new>` | `--dry-run` | Rename across the workspace. `rename --json` applies the edits unless `--dry-run` is given |
| `hints <file>` | `--start-line N --end-line N` | Inlay hints |

## Build & toolchain

| Command | Flags | Purpose |
| --- | --- | --- |
| `compile` | `--project <dir>` | Compile (alias `build`). `alc` when the toolchain is found, else native. `al.useOfficialCompiler` forces either |
| `package` | | Build an `.app` using the same compiler selection as `compile`. Check `backend` with `--json` |
| `pack-compiled` | `[--project <dir>] [--out <new.app>] [--require-bytecode] [--json]` | Build a [standard app with inspectable generated AL](#compiled-apps-with-generated-al) in Rust. Excludes the original AL files. Refuses unsupported input and existing destinations |
| `publish` | `--config <name> [--incremental]` | Compile and publish the `.app` to the BC dev endpoint named in `.vscode/launch.json` or `.zed/debug.json`. `--incremental` uses the RAD API |
| `pack-native` | `--project <dir> --out <path> [--validate [--analyzers <list>]]` | Verified pure-Rust `.app` build. Rejects syntax/manifest/project/binding/artifact errors and writes nothing on failure. Global `--json` returns exact native ranges. `--validate` compiles the source with `alc` after the native checks and compares the two packages (`microsoftSourceCompiled` and `microsoftPackageComparison` in the JSON), with the project's `al.codeAnalyzers` or the `--analyzers` list (a custom analyzer file the repository supplies, found in its own folders or named by a path into it, is refused unless the project is trusted and its trust record lists that file) |
| `download-symbols` | `--project <dir> --source server\|nuget` | Download dependency symbols |
| `authenticate [login\|status\|clear]` | `--tenant <tenant>` | BC / Entra authentication and cached-session management. `authenticate status --tenant <GUID>` reports only that tenant, and `authenticate clear --tenant <GUID>` clears only that tenant's cached sign-in. `authenticate clear` with no `--tenant` clears every tenant the project's launch configurations name. An empty `--tenant` is refused, and so is a daemon `authenticate` request whose `cmd` is not `login`, `status` or `clear` or whose `tenant` is blank or not a string. `authenticate login` needs `--tenant <GUID>` and passes the tenant guard (`--purpose` for a customer tenant, or `--ask-tenant` to type both, exit code 3 on refusal) |

### Native manifest checks

`pack-native --json` and native daemon builds accept trailing commas. Comments
before or inside the root object give one `AL1156` warning at line 1, column 1.
A comment after the root object gives no warning. A warning alone allows the
package to be written.

After syntax and field validation, each repeated property in the same object
gives `AL0317` and blocks the build. Names are case-sensitive after decoding
Unicode escapes. Duplicate locations use one-based UTF-16 columns. Invalid
JSON syntax gives `ALN0100` in `pack-native`. The daemon can reject malformed
JSON earlier during workspace checks. A duplicate identity field such as
`name` can prevent discovery of a new project before the emitter runs.

Both packaging commands limit `app.json` to 1 MiB. `pack-compiled` requires
strict JSON. A comment at the first syntax error gives `AL1156` and other
syntax errors give `ALN0100`. It rejects repeated properties with `AL0317`.
These failures return `invalidManifest` and the code without manifest values
or source locations.

### Compiled apps with generated AL

Open an AL file and choose **AL: Build Compiled App (Require Bytecode)** to
require numeric instructions for every routine. **AL: Build Compiled App
(Generated AL)** also accepts routines that need typed AL expressions.
Both tasks use the app containing the active file. The CLI accepts the same options.

```sh
al-explorer pack-compiled
al-explorer pack-compiled --project "./My App" --out "./Sample.compiled.app" --json
al-explorer pack-compiled --project "./My App" --require-bytecode --json
```

The command runs locally in Rust. It reads the selected project's `app.json` and AL,
compiles supported code to an intermediate representation and generates AL for a
standard extension package. If it cannot compile an input, it stops without falling
back to `package` or `pack-native`. It runs no external compiler and never publishes.

Use AL runtime 10.0 or later. The emitter supports a subset of codeunits, Card
pages and permission sets. Projects with attached resources or user translations
are unsupported. For routines with implicit record scopes, such as a page with
`SourceTable` or a codeunit with `TableNo`, qualify record references explicitly
and enable `NoImplicitWith` in the manifest's `features`. A negative integer
`case` label such as `-1` works. Signed expressions such as `-(1)` are rejected.

The emitted manifest omits source repository details, original
build metadata and preprocessor symbols. It sets `allowDebugging`,
`allowDownloadingSource` and `includeSourceInSymbolFile` to `false`, and
`applyToDevExtension` to `true`.

The CLI reports two counts, including triggers. The default Zed task allows both.

- `bytecodeProcedures` counts procedures converted to numeric instructions and
  generated AL that executes them. In a numeric procedure the return type,
  parameters and locals must all be Integer or all be Decimal. An app may use
  both kinds of procedure.
- `typedProcedures` counts routines whose generated control flow can retain
  individual AL expressions, including formulas.

Both numeric types support addition, subtraction, multiplication, comparisons,
assignment, `if` and `exit`. The default mode keeps calls to other procedures
in typed AL. `var` parameters and mixed declarations always require typed AL.

- **Integer** supports `div`, `mod`, `+=`, `-=`, `*=`, `while` and `repeat…until`.
  Integer `for … to` and `for … downto` loops can use a signed literal end
  value when the body leaves the counter alone. The compiler refuses an
  ascending loop ending at 2147483647 and integer literals outside the range
  of −2147483647 to 2147483647.
- **Decimal** supports pricing formulas such as
  `exit(Quantity * UnitPrice * (1 - Discount / 100));` and constants such as
  `1.175`. Use `Round(Amount * Rate, 0.01)` for explicit precision, optionally
  with a literal direction (`'='`, `'<'` or `'>'`). Omitted precision can depend
  on company setup. That form, qualified calls and calls that could refer to a
  user-defined `Round` require typed AL.
  Dotted literals may have up to 18 digits in total. The generated
  evaluator uses AL Decimal arithmetic, including `/`. Each binary arithmetic
  operation needs at least one Decimal operand. An expression such as
  `Price * (100 + 1)` needs typed AL because computing the inner sum as a
  Decimal could change Integer overflow behaviour. Loops, `div` and `mod`
  also require typed AL in Decimal procedures.

Use **`--require-bytecode`** to refuse the entire build if any routine needs
typed AL or if there are no compiled procedures. A page trigger also causes
refusal, even when all codeunit procedures compile to instructions.

Strict mode adds numeric forms that default mode keeps in typed AL.

- **Integer and Decimal** procedures can assign a named result. It starts
  at zero on each call. Reaching the end, `exit;` and `exit();` all
  return the current value of the named result. For an unnamed numeric
  result, all three paths return zero.
  An explicit `exit(value)` returns that value instead.

- **Decimal** accepts the unqualified built-in `Abs` with one Decimal
  expression, for example `Round(Abs(Actual - Target), 0.01)`. Integer
  arguments are refused. A resolved local helper named `Abs` keeps its own
  meaning. Avoid shadowing the built-in in callers.
- **Integer** evaluates a `case` selector once. Use distinct signed Integer
  literals in the range above, optionally grouped with commas. Nested
  cases and an optional `else` are supported. Ranges, expressions as labels,
  calls and loops inside the `case` are refused. A local helper containing
  the entire `case` can be called in an expression. Each `case` consumes
  one writable slot from the procedure budget.

Strict mode also supports a limited Boolean return type. A procedure such as
`Eligible(Quantity: Decimal; Minimum: Decimal): Boolean` can use
`exit(Quantity >= Minimum);`. All parameters must be passed by value and share
one type, Integer or Decimal. Compare a bare parameter with another
parameter or a numeric literal, in either order, using `=`, `<>`,
`<`, `<=`, `>` or `>=`. An `exit` can return such a comparison or the bare
literal `true` or `false`, as in `if Quantity <= 0 then exit(false); exit(true);`.
Other examples include `exit(0 <= Quantity);`
and `if Balance < -0.01 then exit(Balance <> 0);`. Numeric literals allow one optional
sign and follow the limits above. Decimal parameters accept Integer literals.
Integer parameters reject dotted literals. Falling through returns false.
Locals, assignments, loops, calls and arithmetic are unsupported in these
predicates. Numeric procedures cannot call them. Default mode keeps comparison
predicates in typed AL and rejects predicates using `in`.

In strict mode, an Integer parameter can use `in` with non-overlapping literal values
and ascending ranges, as in `exit(Quantity in [2..5, 10]);`. A Boolean
procedure can join two to eight tests in an `exit` or an `if` condition.
Put each test in parentheses and use either `and` throughout or `or`
throughout. Strict mode rejects nested groups and mixed connectors.
For example, with Integer parameters:

```al
exit((Qty > 0) and (Qty <= Available) and (Status in [1,3..5]));
exit((Status in [1,3..5]) or (Status = Override));
```

With Decimal parameters, use comparisons such as
`if (Price < 0.01) or (Price > Limit) or (Limit <= 0) then exit(false);`.

Strict mode also compiles explicit calls to unique `local` numeric procedures
in the same codeunit. For example, `Round(Net(Amount, Discount) + Tax(Net(Amount, Discount)), 0.01)`
can use Decimal helpers. Arguments must match the parameter types exactly.
Use `1.0` for a Decimal argument. Each call evaluates its arguments once and
gets fresh locals. Qualified calls, overloads, shadowed names, recursion,
and side effects outside the procedure are unsupported.
The compiler allows up to eight helper calls along a call chain, 64 writable
slots and 512 instructions per expanded procedure. The 16,384-byte limit applies
to each input procedure after token cleanup and local renaming. Generated AL
can be larger. A source file can add at most 16,384 instructions
through helper expansion.

Try the [synthetic pricing project](../../crates/al-emit/tests/fixtures/strict-pricing)
with `al-explorer pack-compiled --project crates/al-emit/tests/fixtures/strict-pricing --require-bytecode --json`.
Expect three bytecode procedures and zero typed procedures. In a sandbox,
`Probe.Score(3.0, 19.95, 20.0)` should return `56.26`.

**Recipients can inspect the generated AL in both modes.** The original AL files
are excluded. Object names, public signatures, captions, literals and other
metadata can remain visible. The instructions can be reverse engineered.
The file is unencrypted.
Microsoft's runtime packages use a separate on-premises format. The manifest's
`resourceExposurePolicy` controls access in Business Central and cannot remove
files from an archive.

The bytecode task and `--require-bytecode` write to
`output/<app-id>_<version>.bytecode.app`. The default task writes to
`output/<app-id>_<version>.compiled.app`. The separate paths keep an older mixed
build distinct if the bytecode task refuses a new build. Use `--out`
to choose a new file in an existing directory, relative to the working directory.
An existing destination stays untouched. JSON success includes `backend`
(`native-compiled`), `format` (`standard-app`), `sourceDisclosure`, `appId`, `version`,
`bytes` and `appPath`. The default path is relative to the project. An emission
failure exits with status 1 and reports `success: false`, `code` and `error`.

Before distribution, inspect the archive's generated sources, manifest and public
symbols for unexpected disclosures. Test installation and behaviour against the
original in a disposable sandbox matching the intended Business Central version.
A successful local build alone does not establish cloud acceptance or equivalence.

## Format, refactor, codegen

| Command | Flags | Purpose |
| --- | --- | --- |
| `format <file>`, `format --all` or `format --stdin` | `--check` | Format (check exits non-zero if changes needed). One of the three is required, and they cannot be combined |
| `lint <file or directory>` or `lint --all` | | Lint with the native rules. A directory covers the `.al` files below it, and one without AL source is an error (daemon method `lint` with `directory`) (Microsoft's cops run under alc: `pack-native --validate --analyzers`) |
| `fix <file>` or `fix --all` | `--dry-run --rule <code>` | Apply registered safe diagnostic fixes to one file or the project. `fix --dry-run` with no file previews the project. Report unfixable findings separately |
| `permissions` | `--format al\|xml --name <n> --id <N> --role-id <id>` | Generate permission set |
| `new <dir>` | `--name --publisher --template <t> --runtime <major.minor>` | New project from a built-in or configured user template. Application minimum derives from runtime |
| `generate <kind>` | `--id --name --table --page-type --subject` | Generate page/report/test (`test` requires `--subject`). Without `--id` the object takes the first free ID of its kind in the app.json `idRanges`. An `--id` outside them prints a warning |
| `sort-members <file>` or `sort-members --all` | `--dry-run` | Canonical member order. A file that cannot be sorted safely is named with the reason and left as it is, and the exit code is 1 |
| `organize-files` | `--dry-run` | Rename every `.al` files to `<Type><Id>.<Name>.al` |
| `add-application-area` | `--value <v> --dry-run` | Add `ApplicationArea` workspace-wide |
| `add-tooltips` | `--from-table <t> --dry-run` | Add tooltips from base-app field data |
| `add-data-classification` | `--value <v> --dry-run` | Add `DataClassification` to table fields |

## Insight & analysis

| Command | Args / flags | Purpose |
| --- | --- | --- |
| `trace <event>` | `--depth N (10) --tree` | Event propagation chain (`--tree` = full multi-hop) |
| `intercept` | | Full event interception map + orphans |
| `entrypoints` | | Procedures with no incoming calls |
| `graph` | `--format json\|dot\|summary` (summary, the default, prints node and edge counts), global `--scope workspace\|packages\|all` | Insight graph export. The daemon exports every loaded package by default, and an explicit scope over 50000 nodes plus edges is refused with an error that names the size and the cap. Without `--scope`, a graph over the cap falls back to scope workspace, prints one stderr line with the counts and exits 0. An explicit `--scope all` over the cap keeps the error and exit 1. `--scope workspace` keeps the workspace's objects and the nodes one edge away |
| `insight-stats` | | Node/edge counts |
| `impact <symbol>` | `--table` | Who consumes this symbol/table |
| `stack [file]` | `--project DIR`, `--json`, `--compact` | [Find AL call stack declarations](#stack) offline |
| `field-journey <file> <line> <col> [sources]...` | `--source-dir DIR` (repeatable), `--include-package NAME`, `--callers`, `--json`, `--compact`, `--markdown`, `--svg`, `--html`, `--output PATH` | [Trace one declared table field](#field-journey) offline |
| `suggest-event` | `--object <x> [--kind <k>] [--procedure/--event <x>]`, or `--table <x> [--field <x>]` | Integration-point discovery. `--table` alone gives the events the table publishes and the events with a `var` record of it, and with `--object` it keeps only the events with such a record. `--field` keeps events with a `var` record whose table has the field: the `--table` when one is given (`--event` needs `--object`, `--kind` picks one object when the name exists in more than one kind) |
| `metrics <file>` or `metrics --all` | `--threshold-cyclomatic N --threshold-cognitive N` | Complexity |
| `dead-code` | | Unused procedures/fields/subscribers (with confidence). Exit 1 on a medium or high confidence finding, exit 0 when all findings are low |
| `sql-scan` | | SQL anti-patterns |
| `duplicates` | `--min-tokens N --min-similarity R` | Duplicate code blocks |
| `arch-lint` | | `.alarch.json` architecture rules |
| `native-check` | | Native object/member/range and project semantic checks |
| `free-ids` | `--kind K --object NAME --count N --include-used` | Next free object ID, table field number or enum ordinal inside the `app.json` idRanges |
| `breaking` | `--baseline-app <old.app>` | Breaking API changes. Reports unevaluated when omitted |
| `upgrade` | `--baseline-app <old.app>` | Upgrade impact report. Reports unevaluated when omitted |
| `obsolete` | `--used` | `[Obsolete]` timeline of the loaded packages. With `--used`, the workspace's calls to obsolete procedures |
| `package-diff <old.app> <new.app>` | `--all` | Changes between two versions of a dependency that the workspace's code uses (`--all`: every change) |
| `audit-data` | | Data-classification audit |
| `permission-audit` | | Permission-set coverage audit |
| `profiler-hints [hotspots…]` | | Optimization hints for named hotspot procedures |

### Stack

```sh
al-explorer stack < details.txt
al-explorer stack "Copy details.txt" --project ./Demo --json
```

Paste Business Central **Copy details** on stdin or supply a UTF-8 file
(up to 100,000 bytes and 100 frames). Separate frames with newlines or
backslashes. The command reads one local app, discovered from the current
directory or selected with `--project`. It skips unrelated text and preserves
frame order, including repeated calls.

For `"Dispatch Rules"(CodeUnit 50101).ShipNow line 8`, the result shows the
local declaration as `file:line` and the relative BC offset as `8`. The
1-based line identifies the declared name in the current source. It cannot
establish the failing statement or whether deployed source matches checkout.
When present, the app name and publisher must match `app.json`.

JSON returns an array. Each row has `object`, `kind`, `id`, `member`, `offset`
and `status`. Only `declaration` includes `file` and `line`. Unresolved frames
are `missing`, `ambiguous` (including overloads) or `other_app`. These rows
still exit successfully. Empty or unrecognised input fails.

### Field Journey

Select the field name in its table declaration or at an unambiguous use
such as an assignment, a `Validate` argument or a `Rec` reference. Use a
1-based line and 1-based UTF-16 column. By default only the selected file
is searched. Append individual files or repeat `--source-dir DIR` to search
folders recursively. Include the declaration when starting from a use.
The graph always starts at the declaration.

From the repository root, trace `"Route Code"` in the [dispatch fixture](../../crates/al-explorer/tests/fixtures/Dispatch.al):

```sh
al-explorer field-journey crates/al-explorer/tests/fixtures/Dispatch.al 8 18
al-explorer field-journey crates/al-explorer/tests/fixtures/Dispatch.al 29 31 --compact
al-explorer field-journey crates/al-explorer/tests/fixtures/Dispatch.al 8 18 --callers --html
```

`--callers` adds direct calls to procedures containing a confirmed write.
For example, the six field sites stay unchanged and the page trigger
`OnAction` calls `Demo Routing.Book` at line 74, column 29. The link opens
the call. The numbers beside the writer locate its declaration. JSON adds
a separate `callers` array with a nested `writer` for each call. Positions
are one-based with UTF-16 columns. The scan stops after one hop and skips
ambiguous calls. It cannot establish which record was passed, whether a
write ran or whether an event fired.

To include a local app and a shared folder, run this from the app root.
Use `--source-dir .` on its own to search just the app tree.

```sh
al-explorer field-journey src/Dispatch.al 8 18 --source-dir . --source-dir ../Shared --json
```

The selected file and any listed files are included even outside those
folders. Each folder adds sorted `.al` files (any letter case), skipping
child symlinks, hidden directories, `target` and `node_modules`. Overlapping
paths count once, with explicit files taking precedence for export links.
A missing or unreadable folder stops the command.

To follow a field into one dependency, select its package by name from
the project containing the selected file.

```sh
al-explorer field-journey Client.al 4 13 --include-package "Journey Tools" --callers --json
```

The project needs an `app.json` and a single matching package with complete
embedded AL source. Missing source, generated outlines and multiple versions
stop the scan. Text and JSON identify the package and show archive members
under `package/`. Dynamic `RecordRef.Field` lookups cover local files only.
Markdown, SVG and HTML exports require a local-only scan.

The scan runs without a daemon or tenant. It reports assignments, writes via
`Validate` and `ModifyAll`, reads and uncertain uses. It omits unresolved
references and lists dynamic `RecordRef.Field` lookups separately because
their targets are unknown. Subscriber labels do not establish execution order.

Choose one export format. Use `--output PATH` to create a new report in an
existing directory in the declaration project. Relative paths start at the
working directory. The CLI links sources from the report directory and leaves
stdout empty on success. It refuses existing files, symlinks at the destination,
AL filenames, `app.json` in any letter case, nested app projects and ambiguous
directory aliases. Use the real directory path. JSON and compact output cannot be saved this way.

```sh
al-explorer field-journey src/Writer.al 5 11 --source-dir src --html --output "Reports/Route #1.html"
```

The HTML diagram links to expandable evidence and needs no JavaScript or
network access. The SVG and Markdown link directly to the AL sources.

```sh
cd crates/al-explorer/tests/fixtures
al-explorer field-journey Dispatch.al 8 18 --markdown > journey.md
al-explorer field-journey Dispatch.al 8 18 --svg > journey.svg
al-explorer field-journey Dispatch.al 8 18 --html > journey.html
```

Without `--output`, the CLI writes to stdout. Redirect the export
beside the declaration path as entered, including when that path is a symlink.
If the directory is a symlink, open the export through the same directory
path you supplied to the CLI. Links point from there to the resolved sources.
Keep this relative directory structure when moving the export. Links include
`#L29C27` for line 29, column 27.
Viewers that ignore fragments still show the coordinates in the link text.
Exports include object names and relative paths. To build links, the CLI walks
up the entered directory path as far as the first directory containing
`app.json` or the working directory, whichever it reaches first. If it reaches
neither, it uses only the declaration directory. The export fails if a source
cannot be linked within that boundary. Local `--json` and `--compact` output
keeps resolved file paths, which can include user names. Use the synthetic
fixture for public examples.

## Debug & profiling

| Command | Subcommands / flags | Purpose |
| --- | --- | --- |
| `debug` | `start [--config]`, `breakpoint <file> <line> [--condition]`, `state`, `eval <expr>`, `continue`, `step [over\|into\|out]`, `history [--var]`, `stop [--forget]` | Drive a debug session |
| `snapshot` | `start [--config <name>] --break-on-next <WebClient\|WebServiceClient\|Background\|ClientService> [--snap <spec>]... [--user] [--session-id] [--verbosity snappoint\|full] [--allow-production]`, `status [--context] [--allow-production]`, `finish [--context] [--out] [--wait-started <1-1800 s> [--after <0-540 s>]] [--allow-production]` (`--wait-started` polls until the session has started and finishes `--after` seconds later, default 5, which a web service capture needs), `list`, `show <zip> [--vars] [--fields] [--stop]` | Business Central snapshot debugging. `snapshot status` exits with code 1 when the session state is `Failed`. See [snapshot-debugging](../features/snapshot-debugging.md) |
| `profile` | `start [--config <launch configuration>] [--kind sampling\|instrumentation] [--interval 50\|100\|150] [--break-on-next <WebClient\|WebServiceClient\|Background\|ClientService>] [--user] [--session-id <id>] [--allow-production]` (server and token come from the launch configuration, `--tenant` is the global flag), `status [--context] [--allow-production]`, `stop [--context] [--out] [--allow-production]`, `analyze <path> [--top N]` | CPU profiling through the snapshot debugger. `profile status` exits with code 1 when the session state is `Failed`. `stop` saves `<context>.alcpuprofile` for sampling. `analyze` exits with code 1 for an empty capture and for a file that is no CPU profile, and its JSON holds `state` (`measured`, `estimated`, `empty`, `invalid`) and `timingSource`. `--break-on-next` defaults to `WebClient`. |

## Tests

| Command | Flags | Purpose |
| --- | --- | --- |
| `tests` | | Discover `[Test]` codeunits/methods |
| `test-run <id>` | `--name --method --config --live --tenant --company --live-timeout-ms` | Run one codeunit/method using the selected native or live-BC backend. Exits 1 when a test failed, when no codeunit has the ID, when the codeunit is not a test codeunit and when it has no test method named by `--method` (that method is listed as failed). When no selected test ran (each was skipped or none was found) it exits 4 and prints `No test ran: <reason of the first skip>` on stderr, and `--json` adds `noTestRan` and `noTestRanReason`. A run where some tests ran and some were skipped exits as before and shows the skipped count |
| `test-run-all` | `--live --tenant --company --live-timeout-ms --parallel --timeout-ms N --junit-out P --cobertura-out P --filter G --coverage` | Run all (router decides backend) |
| `test-coverage` | | Qualified/transitive static coverage summary. A call to an overload that cannot be picked is listed in `unresolvedCalls` and not credited |
| `test-classify` | | Routing decision per test |
| `test-affected <files…>` | | Tests affected by changed files |
| `test-results` | `--codeunit --method` | Persisted result history |
| `test-mutate` | `--files … --parallel --timeout-ms N` | Mutation testing |
| `test-snapshot` | `capture <id> <codeunit-name> <method> …`, `validate <path>`, `replay <path> --bc-version V`, `diff <a> <b>` | Validate or compare test snapshot files offline. Capture and replay run a live test and require `--tenant <guid>`. See [live execution and exit codes](../features/native-test-runtime.md#opting-in-to-live-execution). |

## Translation

| Command | Subcommands | Purpose |
| --- | --- | --- |
| `xlf` | `generate [--project]`, `refresh <lang.xlf> [--generated <g.xlf>]`, `untranslated <lang.xlf>`, `suggest <lang.xlf>` | XLIFF workflows (`refresh` finds the `.g.xlf` when `--generated` is omitted, edits the language file in place, and exits with 1 without writing when either file is refused) |
