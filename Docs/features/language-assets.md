# Language Assets & Schemas

**Locations:** `languages/al/`, `snippets/`, `themes/`, `schemas/`. **Status:** ✅ shipped
(all of `languages/al/` and `themes/` are **generated**, see the warning)

These are the static assets Zed loads to make AL feel native: the language config, tree-sitter query
files, snippets, themes, and JSON schemas for project files.

> ⚠️ **Generated, do not hand-edit.** Everything in `languages/al/` is generated output (canonical
> `.scm` queries are copied from `tree-sitter-al/queries`. Zed-specific config and supplemental queries
> come from generator templates), and `themes/bc-themes.json` is generated from Business Central VS
> Code theme data. Edit the generators or templates. `brackets.scm`, `indents.scm` and `outline.scm`
> have no generator: edit them in `tree-sitter-al/queries`. Run `make language` for `languages/al/`,
> and run `make grammar` for grammar data or themes. The generator rejects unknown files under
> `languages/al/`.

## `languages/al/`

| File | Purpose |
| --- | --- |
| `config.toml` | Zed language registration: name "AL", grammar "al", `.al` suffix, `//` and `/* */` comments, bracket pairs with their autoclose and newline rules, word chars, `al-lsp` server |
| `highlights.scm` | syntax highlighting: keywords, types (including the element types in `List of [...]`, `Dictionary of [...]` and `array[N] of`), object names, procedure, trigger and event names, calls, variables, labels and parameters (including names that are keywords), properties, attributes, literals, comments, preprocessor directives and inactive code, operators (including a leading sign) and punctuation. The keyword lists and the capture for each token class come from the TextMate grammar in Microsoft's AL extension |
| `outline.scm` | document outline (objects, procedures/triggers, events, keys, enum values, and the executable scopes nested under a callable: `if`, `case`, `for`, `foreach`, `while`, `repeat` and `with`, each named after its own expression, and `begin`, named by its keyword) |
| `locals.scm` | scopes (the file, objects, procedures, triggers, events, `begin` blocks, `if`, `case`, loops and `with`), definitions (objects, procedures, triggers, events, variables, labels and parameters, including names that are keywords) and references (identifiers, and a variable named after a keyword where it is a loop variable or a value). Zed does not load this file (Zed's documentation for language extensions does not list `locals.scm`); it is kept because the grammar crate exports it as `LOCALS_QUERY` for other tree-sitter users |
| `textobjects.scm` | text objects: procedures, triggers and events as functions (the `begin` block as the inside), objects, sections and keys as classes, and comments |
| `folds.scm` | folding regions (objects, sections, keys, enum values, procedures, triggers, events, `var` sections, blocks, control statements, case branches, argument lists, `#region` blocks). Zed does not load this file (Zed's documentation for language extensions lists the query files it reads, and `folds.scm` is not one of them). Folding in Zed comes from the folding ranges of `al-lsp`, which also fold `#region` blocks. The file is kept because the grammar crate exports the same query as `FOLDS_QUERY` for other tree-sitter users. |
| `indents.scm` | auto-indentation rules |
| `brackets.scm` | bracket matching for `()`, `[]`, `{}` and the keyword pairs `begin`/`end`, `case`/`end`, `repeat`/`until`, and `while`, `for` and `foreach` with their `do` |
| `inline_values.scm` | inline value hints while debugging (variable and parameter declarations) |
| `injections.scm` | language injection points |
| `overrides.scm` | marks comments and strings as the `comment` and `string` scopes, which the `not_in` bracket rules in `config.toml` read |
| `semantic_token_rules.json` | maps the LSP semantic token types (from `al-lsp`) to Zed theme classes, each the style Microsoft's AL extension gives the same construct (e.g. `builtinType→@type.builtin.al`, `tableField→@variable.other.member`, `excludedCode→@comment.unused`). The `.al` classes are defined by the BC themes and fall back to their generic prefix in other themes |
| `tasks.json` | the AL task list Zed's task picker shows: compile, package, download symbols, authenticate, project-wide lint and format, dependency queries, project analysis reports, workspace fixups and test runs, all `al-explorer` subcommands. The tasks that connect to a cloud tenant ask for its GUID in their terminal (`--ask-tenant`). Work on the symbol or line under the cursor (subscribers of an event, the source of a subscriber, composed objects, impact, suggested events, sorting members) is a code lens or code action on that line instead, so it cannot run in the wrong place |
| `runnables.scm` | one inline run button next to each procedure of a codeunit that has a `[Test]` attribute, with the attribute name in any case, tagged `al-test`. Other attributes on the same procedure, such as `[HandlerFunctions]` or `[TestPermissions]`, add no second button. The button runs the task `AL: Run Test <procedure name>` (`AL: Run Test $ZED_CUSTOM_method` in `tasks.json`), which passes the codeunit id and the procedure name (`$ZED_CUSTOM_codeunit`, `$ZED_CUSTOM_method`) to `al-explorer test-run --method`. The button appears only when the procedure name holds letters with their combining marks, digits, spaces, `_`, `-` and `.`, inside the double quotes of a quoted name, and does not start with `-`. A name with any other character gets no button. Zed runs the task as one command line through the user's shell, which reads the name, so the name rule keeps shell syntax out of that line, and a name that starts with `-` would read as an option of `al-explorer` |

### Choosing the app and reading the output

The inline test button starts in the [open file's directory](https://zed.dev/docs/tasks#variables).
The CLI looks for the nearest parent with an `app.json`. This lets you run a single test in a
worktree with several apps, even if two apps use the same codeunit ID.

**AL: Build Compiled App (Generated AL)** uses the same directory rule. It runs
[`al-explorer pack-compiled`](../reference/cli-commands.md#compiled-apps-with-generated-al)
locally. The standard `.app` contains inspectable generated AL and excludes the
original AL files. The task reports bytecode and typed routine counts. Typed
routines can retain AL expressions. Run `al-explorer pack-compiled --require-bytecode`
in a terminal to refuse these builds. Metadata and generated instructions remain
inspectable. **AL: Package (.app)** keeps its ordinary build behaviour.

**AL: Dependency Graph** prints Graphviz DOT with an edge for each dependency. Use
`al-explorer deps` for a list of direct dependencies. **AL: Check Toolchain** reports missing
tools and prints the commands to install them.

### `al-explorer` must be on `PATH`

`tasks.json` and `runnables.scm` are a pair: the runnable queries emit the `al-test` tag that task
entries subscribe to, so a tag added to one needs a task in the other or the inline run button
resolves to nothing. The smoke test
`every_runnable_tag_has_a_task_that_subscribes_to_it` enforces that, and
`every_al_test_task_runs_the_test_beside_the_button` checks that the `al-test` task takes the
codeunit and method captures.

Both invoke a bare `al-explorer`. Stable Zed task JSON cannot address a binary inside the extension
work directory, so the extension's own downloaded copy is not reachable from a task. The tasks
need `al-explorer` on `PATH`. For a release, [verify and extract the matching archive](../../README.md#tasks-and-test-buttons).
For a local build on Linux or macOS, `make install` copies the tools to `~/.local/bin`.
Avoid a symlink into an `al-lsp-*` folder. The extension removes older downloads on upgrade.

When a project opens, v0.6.0 checks the server's `PATH` without starting a shell or running
the CLI. On Linux and macOS, v0.5.4 also checks the login shell's `PATH` if needed.
If the server can't find `al-explorer`, it shows each user a message once with installation
instructions and a button to open the report. The **AL: Doctor** task needs `al-explorer`,
so on a fresh install use the **AL: Doctor** code action in an AL file (`al.doctor`).
It opens a report about the server, the project, ALTool, the .NET SDK, the index and
`al-explorer`, with the install step for what is missing. Remove `al-lsp/.explorer-notice-shown` in
the user data folder to see the message again.

The AL tasks also have alternatives that work without `PATH` through LSP commands (`al.downloadSymbols`,
`al.compile`, …) and the resolved **AL Tools** MCP server, neither of which needs the sidecar.

### Check the task CLI version

Your task shell can add directories to `PATH` or change their order. To check the executable
that a task finds, use the same Zed worktree and task shell as the AL tasks.

Run `al-explorer version` in Zed's task picker and compare the version with the
**Language server** line in the **AL: Doctor** code action.

In v0.6.0, you can also use `--check-task-cli` to see the executable path.

1. Open the **AL: Doctor** code action. Copy the absolute `al-lsp` path on the language server line.
2. In Zed's task picker, run that path with `--check-task-cli` as a one-off command. For example,
   in a POSIX shell use `'/path with spaces/al-lsp' --check-task-cli`. In PowerShell use
   `& 'C:\path with spaces\al-lsp.exe' --check-task-cli`. Substitute the trusted path from step 1.
3. Compare the reported `al-explorer` path and version with the expected server release.

Only run this check if you trust the task's `PATH`. It runs the first executable on absolute
PATH entries with `--version` and waits up to three seconds. It skips shell aliases, functions
and relative directories. On Windows it reports a selected batch file without running it.
A missing CLI, a timeout and an unavailable version have separate messages. Older CLIs can
reject `--version`. The check never falls back to a daemon command. A difference is advisory,
and a match cannot prove identical builds or protocol compatibility.

## Snippets

- `snippets/al.json`: 78 AL code snippets with tab stops: procedures, triggers, events and event
  subscribers, control flow (if/case/for/foreach/while/repeat), assertions, `with…do`, error handling,
  test attributes, integration/business events, test setup/teardown.
  Zed offers them from this file. al-lsp does not send snippet completion items.
- `snippets/json.json`: launch/attach debug configurations for on-premises and cloud Business
  Central environments. Every emitted field is checked against `debug_adapter_schemas/al.json`.

## Themes

`themes/bc-themes.json` provides Business Central dark and light themes generated from Microsoft's VS
Code theme data, with a fallback chain so every token type renders.

## JSON schemas (`schemas/`)

Draft-07 JSON Schemas for the project files you hand-edit (associate them with Zed's bundled JSON LS
via `json.schemas`, see [`examples/zed-settings.jsonc`](../../examples/zed-settings.jsonc)):

| Schema | Validates | Highlights |
| --- | --- | --- |
| `app.json` | the app manifest | required id/name/publisher/version. Runtime, target, dependencies, features, idRanges, resourceExposurePolicy, launch, marketplace metadata |
| `settings.json` | `al.*` LSP settings | every setting. No in-editor autocomplete in v0.6.0: the extension builds against Zed extension API 0.7 |
| `ruleset.json` | `*.ruleset.json` | per-code severity overrides (Error/Warning/Hidden/Info/None) |
| `alarch.json` | `.alarch.json` | native architecture lint rules, object-kind scopes, and literal/regex matching |
| `appsourcecop.json` | `AppSourceCop.json` | AppSourceCop severity + per-rule config |
| `migration.json` | `migration.json` | data-upgrade (table/field ownership) manifest |

## Microsoft comparison

The official extension ships a TextMate grammar plus its own schemas. This project uses **tree-sitter
queries** instead of TextMate scopes (more structural and reused by the native parser), generates
themes from BC's own theme data, and ships the same family of project-file schemas so editing
`app.json`/rulesets/`AppSourceCop.json` is validated on every Zed channel today. Snippets cover the
same common patterns plus event/test scaffolds.

## Why this approach

Driving the editor assets from generators with a single source of truth (the grammar and BC theme
data) prevents the classic drift where the highlighter, the outline, and the analyzer disagree.
Tree-sitter queries give Zed structural awareness (highlights, outline, indents, brackets, text objects, runnables) that a flat TextMate
grammar cannot, and the generated-file discipline (with `make language` + release-hygiene drift checks)
keeps Zed's grammar and queries in sync with the native parser. One intentional boundary remains:
the Wasm grammar that Zed runs has no access to `app.json`'s `preprocessorSymbols`, so Zed's
query-driven highlighting, outline and indentation follow the grammar's default `#if` branch,
whereas diagnostics, symbols, folding and navigation from `al-lsp` parse with the owning app's
`preprocessorSymbols`.

## How to use

These load automatically when the extension is installed. To get project-file autocomplete/validation,
add the `json.schemas` block from `examples/zed-settings.jsonc`. Use `make language` after changing
Zed templates or canonical queries. Use `make grammar` after changing grammar, extracted language
data, or theme inputs. It requires the Microsoft AL extension and tree-sitter CLI.

## Compatibility boundaries

- Hand-editing `languages/al/` is unsupported and will be overwritten/rejected.
- Ordinary CI regenerates the self-contained `languages/al` package. Full grammar/data/theme
  regeneration is intentionally a manual pinned-input workflow because it needs Microsoft's
  proprietary AL extension: use **Verify generated assets** with an archive URL and SHA-256, or set
  `AL_EXTENSION_PATH` locally and run `scripts/check-release-hygiene.sh --full-regenerate`.
  This keeps `extension.toml` grammar rev, the submodule gitlink, generated queries, and the
  external input boundary explicit.
