# Parsing & Syntax Engine

**Module:** `crates/al-syntax/src/`. **Status:** ✅ shipped

The syntax layer is the foundation everything else stands on. It wraps the bundled `tree-sitter-al`
grammar and turns parse trees into the structured information that completions, hover, definitions,
symbols, folding, formatting, and analysis all consume. It is transport-agnostic: it speaks in
`SyntaxRange`/`SyntaxPosition`, never in LSP types.

## Overview

| Capability | File | What it produces |
| --- | --- | --- |
| Parser wrapper | `parser.rs` | `ParseResult` (tree + errors), incremental & thread-local "quick" parsing |
| Semantic token extraction | `tokens.rs` | 47 AL-aware token classes, delta-encoded for LSP |
| AST navigation | `navigation.rs` | node-at-position, object/procedure info, reference collection |
| Folding | `folding.rs` | foldable regions (blocks, procedures, comments) |
| Document symbols | `symbols/` | hierarchical outline (objects → members). Sections, controls, data items and executable scopes nest at most 64 levels: a symbol at that depth is listed without its children, so a generated file with thousands of nested blocks does not overflow the thread stack |
| Completion context | `context.rs` | member/enum/type/default context detection |
| Type resolution | `type_resolver.rs` | variable/field type inference in scope |
| Member sort | `sort.rs` | canonical member ordering |
| Complexity | `complexity.rs` | cyclomatic + cognitive complexity per procedure |
| Formatting | `formatting/` | indentation/keyword-casing formatter |
| Native lint | `lint.rs` | rule registry plus file-local `AL-NL001`/`002`/`005`–`007`/`010` diagnostics. Workspace and graph rules are composed by `al-analysis` |
| Language data | `language_data.rs` | data-driven keyword/builtin/type tables |
| Traversal & encoding | `traversal.rs`, `lib.rs`, `source_lines.rs` | tree walking + UTF-16 ⇄ byte conversion |

## How it works

### Parser (`parser.rs`)

`AlParser` loads the grammar through the Rust binding's `tree_sitter_al::LANGUAGE` constant and
offers three entry points:

- `parse(text)`: full parse → `ParseResult`.
- `parse_incremental(text, old_tree)`: reuses a previous tree. The document store does not call it.
  Each edit drops the cached tree, so the next request parses the whole file again.
- `parse_quick(text)`: a thread-local cached parser for one-shot use.

Each entry point has a `_with_symbols` form that defines preprocessor symbols. The document store and
`FileIndex` parse a file with the `preprocessorSymbols` of the `app.json` that owns it
(`FileIndex::preprocessor_symbols_for`), so `#if` blocks on those symbols are active.
Embedded package sources are parsed with the symbols listed in the package's `NavxManifest.xml`.
Note that the Wasm grammar loaded by Zed cannot read `app.json` and therefore evaluates `#if`
directives with no project symbols (default branch) for query-driven highlighting, outline and
indentation, while `al-lsp` diagnostics, document symbols, folding and navigation follow the
owning app's `preprocessorSymbols`.

Errors are collected from `is_error()` nodes, `is_missing()` nodes (reported as
`Missing {kind}`), and grammar recovery nodes (`legacy_local_incomplete_procedure_pair`
reported as a missing `end` at the successor procedure, and stray top-level recovery tokens
under `source_file` reported as unexpected top-level text), so syntactic diagnostics reflect
both garbage and absent-but-required tokens while keeping surrounding symbols navigable.

### Semantic tokens (`tokens.rs`)

A single tree walk classifies every meaningful node into one of **47** token types: the 12 standard
LSP types plus 35 AL-specific ones (e.g. `OBJECT_KEYWORD`, `BUILTIN_TYPE`, `TABLE_FIELD`,
`PAGE_CONTROL`, `PAGE_ACTION`, `TRIGGER_NAME`, `EVENT_CREATION`, `EVENT_SUBSCRIPTION`,
`QUERY_DATA_ITEM`, `XMLPORT_FIELD_ELEMENT`, `EXCLUDED_CODE`, …). Tokens are delta-encoded per the LSP
spec, and byte offsets are converted to UTF-16 columns via a per-line lookup table. Multi-line block
comments and strings emit one token per line. Context-sensitive cases (such as `key_declaration`
classified as `TABLE_KEY`, and `object_section` headers classified as `QUERY_DATA_ITEM`,
`QUERY_COLUMN`, or `XMLPORT_TABLE_ELEMENT` based on their keyword child)
are handled by inspecting siblings rather than guessing from text. The traversal collects children
via a cursor and walks them in reverse for a stack-based DFS to avoid O(n²) behavior.

### Navigation (`navigation.rs`)

The parser counts rows on line feeds only, and `alc` also ends a line at a lone carriage return. Source
text is therefore converted where it is read (`al_syntax::lone_cr_to_lf`, called by the file index and
the document store). The conversion is one character for one, so positions stay the same. A command
that rewrites a whole file writes the line feeds. A rename and the package keep the file's own ones.

Position-aware helpers used by go-to-definition, references, and rename:

- `find_node_at_position`: LSP position → tree-sitter node (UTF-16 → byte conversion).
- `find_object_declaration` → `ObjectInfo { kind, id, name, range }`.
- `find_procedure_at` → `ProcedureInfo { name, parameters, return_type, is_local, range }`.
- `find_variable_references`, `find_call_references`, `find_event_subscriber_references`,
  `collect_call_site_names`: reference collection with exact-span dedup.

`extract_object_name` reads the `name` field of the object header (`tree-sitter-al/grammar.js`). When
that field is missing, as in a partly parsed header, it scans the children for
identifier/quoted-identifier/string/name nodes.

### Type resolution (`type_resolver.rs`)

`TypeResolver` collects all variables visible at a cursor (local, parameter, global, implicit
`self`, and trigger-implicit such as Rec, xRec, CurrPage, …) and resolves a name to a
`VariableDecl { name, type_name, type_subtype, is_var, scope, range }`. Object kinds map to AL types
(`table`/`tableextension` → `Record`, `page`/`pageextension` → `Page`, etc.), and tables expose
implicit `Rec`/`xRec` in triggers and pages. This is what powers member-access completion, hover, and
the `with`-elimination refactor.

### Complexity (`complexity.rs`)

`compute_complexity` returns per-procedure cyclomatic complexity (decision points + 1) and cognitive
complexity (Sonar-style nesting-weighted). Decision sources: `if`, `for`, `foreach`, `while`,
`repeat`, each `case` branch, and `and`/`or` operators. Nested procedure declarations are emitted as
separate entries with `nestingDepth`. Their decisions are excluded from the enclosing procedure so
scores are not double-counted. Exposed via `al-explorer metrics` and the shared daemon/LSP metrics
method.

### Formatting (`formatting/`)

A keyword-driven state machine (`format_al`, `format_range`) that reindents AL using `begin`/`end`,
`var`, `if`/`then`, `repeat`/`until`, `case`/`of`, paren depth, and property-continuation tracking.
All `FormatOptions` are honored: `tab_size`, `insert_spaces`, `keyword_casing`
(Preserve/Lower/Upper, applied to keyword tokens of the parse tree only), `blank_lines_between_procedures`, `max_line_length`, `brace_style`, and
`sort_properties`. The advanced options are available through `.alformat.json` and matching
`al.formatting.*` editor settings. Line wrapping intentionally targets supported single-line object
properties rather than attempting general expression reflow.

The `if` and `else` of a conditional `TableRelation` belong to the property value, so each branch
line sits at the level of the property, as in Microsoft's formatter. A comment takes its position
from the next code line, past any directive at column 0. Formatting a formatted file changes
nothing.

A whole document format applies every option. A range format (`format_range`) formats the whole
document for context and returns one edit for the selected lines. It applies indentation, keyword
casing and `blank_lines_between_procedures`, so a gap between two procedures inside the selection
gets the policy's count of blank lines, the same as a whole document format. It skips the options
that move or split lines: `brace_style`, `sort_properties` and the `max_line_length` wrap. A
document with CRLF line endings keeps them in the edit.

### Sort (`sort.rs`)

`sort_members(text, symbols)` sorts every object in the file on its own. The syntax tree gives the
lines of each member: its attributes, the comments directly above it and the comment that ends its
last line belong to it, whatever its body contains. The order is the preamble first (object
properties and sections such as `fields` and `keys`, which alc rejects after a procedure), then
`var` blocks in source order, then triggers alphabetically, then procedures alphabetically
(including local/internal/protected). Headers, braces and text between objects stay as they are,
and each line keeps its own line ending.

A directive between the members of a body stays on its line. Members are sorted between one
directive and the next, so a member keeps its side of every `#if`, `#region` and `#pragma`.

The sorted text is returned only after a check. It is parsed with the project's preprocessor
symbols, and a file with `#if` also with no symbols and with every symbol it names. In each build
it must have no syntax error and the same members with the same text in the same object, and
sorting it again must change nothing. Otherwise the result is a `SortRefusal` that says why: a
syntax error, no object, a member that shares a line with a brace or another member, code that the
sorter does not recognise, or a member that would change in a named build. The CLI, `--all`, the
editor action and the daemon (with MCP) all call this one function.

### Language data (`language_data.rs`)

All AL vocabulary (keywords, builtin functions, object types, implicit variables, page controls,
single-statement openers, token classification) is loaded **from JSON** in `tree-sitter-al/data/`
via `LazyLock` singletons, not hard-coded. The Record method catalog is the exception: it lives in
`crates/al-syntax/data/record_methods.json` and is regenerated from Microsoft's CodeAnalysis
assembly with `make record-methods`. This is how the project keeps parity with Microsoft's
keyword/type/builtin lists from a single source of truth.

## Microsoft comparison

| Aspect | This project | Microsoft AL extension |
| --- | --- | --- |
| Grammar | tree-sitter AL grammar (generated), used natively in Rust | TextMate grammar for highlighting + the .NET compiler for structure |
| Tokenization | 47-class semantic tokenizer, AL-aware | TextMate scopes + server semantic tokens |
| Reusability | tokens/nav/complexity available to LSP, CLI, MCP, and analysis | coupled to the VS Code extension/server |
| Complexity metrics | built-in (`metrics`) | not provided |
| Formatter | native, fast, all documented native options wired | compiler/extension formatter (broader compatibility surface) |

## Why this approach

A tree-sitter front end gives error-resilient parsing that runs in-process in Rust on
every surface (the editor, the CLI, CI, and MCP tools) instead of only inside a .NET
language server. Driving the vocabulary from generated JSON data (rather than hard-coded lists) keeps
the parser and the analysis layer in sync with the grammar and avoids the classic "the highlighter
and the analyzer disagree about what a keyword is" drift.

## How to use

- **Implicitly** through every editor feature (highlighting, outline, folding) and analysis command.
- **`al-explorer parse <file>`**: node/error counts and parse time.
- **`al-explorer tokens <file>`**: semantic tokens.
- **`al-explorer metrics <file> [--all] [--threshold-cyclomatic N] [--threshold-cognitive N]`**:
  complexity (Zed task: *AL: Complexity Metrics*).
- **MCP:** use `al_call` for the matching shared methods (`parse`, `metrics`, `documentSymbols`,
  `foldingRanges`, and `semanticTokens`).
- **`al-explorer format <file> [--check] [--all]`** and **`sort-members`**: formatting/sort.

## Limitations

- ✅ **Native lint is active.** File-local `AL-NL001`/`AL-NL002`, `AL-NL005`–`AL-NL007`, and
  unused-local `AL-NL010`,
  project-semantic `AL-NC001`–`AL-NC006`, resolved transaction-stack `AL-NL003`/`AL-NL004`,
  obsolete-use `AL-NL008`, and architecture-layer `AL-NL009` diagnostics share the editor,
  CLI/daemon, and native build surfaces. `al.enableNativeLint` and `al.nativeLintRules` are
  honored.
- 🟡 Two cases parse without `preprocessorSymbols`, so `#if` blocks on those symbols are inactive
  there: text sent to the daemon with no file path (`sort-members` with supplied content), and a
  file outside every app. A package's virtual source file takes the package manifest's symbols,
  unless same-named packages list different ones.
- 🟡 Formatter line wrapping is intentionally limited to supported single-line object properties.
  It does not attempt general expression reflow.

## Maintenance invariants

Keep native lint output distinct from Microsoft
analyzer diagnostics, preserve conservative obsolete/architecture semantics, and keep
`schemas/settings.json`, settings docs, and README wording in lockstep with behavior.
