# Scaffolding & Code Generation

**Modules:** `crates/al-project/src/scaffold.rs`, `crates/al-analysis/src/generators.rs`,
`crates/al-analysis/src/permissions.rs`.
**Status:** ✅ shipped

The toolchain can create whole AL projects, generate common objects from existing symbols, and emit
permission sets, all natively, with consistent identifier escaping and atomic writes.

## Project scaffolding (`scaffold.rs`)

`create_project(dir, config)` writes a new project: `app.json` (with a freshly generated app id and
template-appropriate target, features, and analyzers), `.gitignore`, a `.zed/debug.json` launch
config, and template source files. It refuses a directory that already holds an `app.json`.
Writes are atomic (temp + rename) so a crash never leaves a half-written file. Project name,
publisher, template, and AL runtime are supplied by the CLI or daemon request. `--app-id <guid>`
(`appId` on the daemon request) sets the app id instead of generating one. `--tenant <guid>` and
`--environment <name>` (`tenant` and `environment` on the request) put that tenant and environment
name into the cloud entries of `.zed/debug.json` and also write `.vscode/launch.json` with the same
cloud entries (`type` `al`, `launch` and `attach`, `schemaUpdateMode`, `breakOnNext`), so the
project opens in VS Code's AL extension too. Without `--tenant` the output is unchanged and no
`launch.json` is written. The minimum
Business Central application version is derived from the runtime compatibility line (for example,
runtime `17.0` produces application `28.0.0.0`), so generated manifests do not carry a stale
calendar-based release constant.

Templates:

| Template | Produces |
| --- | --- |
| `default` / `pte` | starter `HelloWorld.Codeunit.al` |
| `appsource` | starter codeunit, `AppSourceCop.json` (schema properties only) and the `TranslationFile` + `GenerateCaptions` features |
| `library` | a library codeunit |
| `test` | a test codeunit with `[Test]` procedures |
| `copilot` | a Copilot capability enum extension, a participant codeunit that sends the prompt to the Azure OpenAI codeunit as a chat message and returns the last chat message (endpoint and key left empty) and a prompt helper codeunit. No `capabilities` entry in app.json (deprecated from runtime 4.0) |
| `agent` | two plain codeunits, an entry point and a job handler that echoes its input. It uses no Agent API and does not call a model |
| `api` | a REST API page |

The `appsource` template leaves four things for the author to fill before AppSourceCop passes.
`create_project` lists them in `fieldsToFill` in the JSON result (set only for this template), and
`al-explorer new` prints them after the file list. Each item names the field and the rule that
reports it:

- app.json `brief`, `description`, `privacyStatement`, `EULA`, `help`, `logo`, `contextSensitiveHelpUrl`: AS0051 needs a value.
- app.json `url`: AS0052 needs a valid URL.
- app.json `idRanges`: AS0084 needs a range inside the publisher's AppSource allocation (50100-50149 is refused).
- AppSourceCop.json `mandatoryPrefix`, `mandatorySuffix` or `mandatoryAffixes`: AS0054 needs one set.

## Object generators (`generators.rs`)

From workspace symbols. Without `--id`, `al-explorer generate` gives the object the first free ID
of its kind inside the `app.json` `idRanges` (the same allocation as `free-ids`), and an `--id`
outside those ranges prints a warning.

- `generate_page`: a List/Card/Document page with a repeater/layout built from a table's fields
  (skips FlowFields and system fields like `SystemId`/`SystemCreatedAt`).
- `generate_report`: a report with a dataset dataitem + columns from a table's fields.
- `generate_test`: a test codeunit with `[Test]` stubs for each public method of a subject symbol.

The daemon method `generate` takes `kind` (`page`, `report` or `test`), `name`, `table`, `pageType`
(`List`, `Card` or `Document`) and `subject`. Only an absent key gets a default: `page`, `NewPage`,
`NewReport` or `NewTests`, and `List`. A value that is blank, `null`, no string or not in the list is an
invalid params error that names the key, also for a key that the kind does not use. `al-explorer generate`
and the MCP tool `al_call` pass the values on and report the same error.

Each control and column is named after its field. The names of the fields, of the `Group` repeater or
`General` group, and of the report data item share one list that ignores letter case, so a name that is
taken gets a number (`Group2`). A name that AL reserves is in quotes (`field("begin"; Rec."Begin")`). The
field reference keeps the name in the table. A page for a table with a field named `Rec` does not compile
in a project without the `NoImplicitWith` feature, because `Rec` then means the field.

All generated identifiers are escaped via `permissions::al_escape_name()` (`"` → `""`), shared with
scaffolding and permission generation for consistency.

## Permission set generation (`permissions.rs`)

Scans the workspace for object declarations and renders a permission set, mapping each object to its
permission: tables → `tabledata "Name" = RIMD`. Pages/codeunits/reports/xmlports/queries →
`type "Name" = X` (Execute). Extension objects and non-permissioned objects (enum, interface,
profile…) are skipped. Output is **AL** (`permissionset <id> "Name" { Assignable = true, Permissions
= … }`) or **XML**. The AL output is sorted by type then name. The XML follows the file Microsoft's
AL command "Generate permission set as XML file containing current extension objects" writes
(`al/generatePermissionSet` of AL 18.1): `ObjectID`, numeric `ObjectType`, the five flags, an empty
`SecurityFilter`, a TableData row (0, RIMD) and a Table row (1, X) per table, and the kinds in
Microsoft's order. Within a kind the ids ascend, where Microsoft follows source file order. A
RoleID over 20 characters is refused, as BC's schema allows 20. A test compares the full file with one
the real language server wrote for a synthetic project. The UTF-8 byte order mark Microsoft writes is
not added, and importing the file into Business Central was not tried.

## Shell completion generation

`al-explorer generate-completions <shell>` generates a tab-completion script for the `al-explorer`
CLI itself (bash, zsh, fish, elvish, or PowerShell) via `clap_complete`. It has nothing to do with
symbol data. `--json` returns `{ shell, script }`. Without it, the script is printed to stdout for
sourcing/installing into the shell's completion directory. See the
[CLI reference](../reference/cli-commands.md).

## Microsoft comparison

| Aspect | This project | Microsoft AL extension |
| --- | --- | --- |
| New project | ✅ + Copilot and API templates, and an `agent` starter of two plain codeunits (no Agent API) | ✅ (`AL: Go!`, fewer templates) |
| Page/report/test generators | ✅ CLI and daemon | partial (snippets, some wizards) |
| Permission-set generation | ✅ (AL + XML, from objects) | ✅ `AL: Generate permission set containing current extension objects` and its XML variant |

The Microsoft AL extension has two permission set commands (`al.generatePermissionSetForExtensionObjects`
and `al.generatePermissionSetForExtensionObjectsAsXml`). The AL output here matches the extension's
object set. Microsoft also writes `table` rows, this generator writes `tabledata` rows only.

## Why this approach

Project and object scaffolding from the same engine that already understands your symbols means
generated pages/reports/tests are accurate (real field lists, real method signatures) and consistently
escaped, and permission sets stay in sync with the objects you actually ship. Atomic writes and
deterministic output make these safe to run in scripts and CI.

## How to use

```
al-explorer new <dir> --name <Name> --publisher <Pub> --runtime <major.minor> \
    --template default|pte|appsource|library|test|copilot|agent|api
al-explorer permissions --format al|xml --name <Name> --id <N> [--role-id <Id>]
al-explorer generate <kind> [--id <N>] --name <Name> [--table <T>] [--page-type <T>] [--subject <S>]
al-explorer sort-members [file] [--all] [--dry-run]
al-explorer organize-files [--dry-run]
```

`sort-members` leaves a file as it is when the sorted text could differ in more than member order,
and prints `Not sorted: <file>: <reason>`. `--all` sorts the other files and exits with 1.

Test generation requires `--subject` so each emitted `[Test]` procedure targets a named codeunit method.

MCP reaches the same dispatcher operations through `al_call`: `newProject`, `permissions`,
`generate`, `sortMembers`, and `organizeFiles`. The language package's tasks include *AL: New
Project*, *AL: Generate Permission Set* and *AL: Organize File Names*, which run `al-explorer`
from `PATH`. No LSP execute command covers scaffolding.

## Compatibility boundaries

- User templates are loaded from `AL_TEMPLATES_DIR`,
  `$XDG_CONFIG_HOME/al/templates`, or `~/.config/al/templates`. Each template directory contains
  `template.json` and a `files/` tree. File names and contents support project placeholders.
  Traversal and symlink escapes are rejected.
