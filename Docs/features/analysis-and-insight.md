# Analysis & Insight Engine

**Modules:** `crates/al-insight/src/` (graph engine) + analysis queries in
`crates/al-analysis/src/queries/`. **Status:** ✅ shipped

The graph-based analysis engine is available through the shared daemon, `al-explorer --json`, MCP,
and checkout-local contributor tasks. Results are sorted so CI output remains stable across runs.

## The insight graph (`insight/`)

The foundation is a directed graph built from the symbol index **and** workspace source, merged so
both package symbols and your code contribute.

| Component | File | Role |
| --- | --- | --- |
| Graph model | `graph.rs` | petgraph `DiGraph` of `InsightNode` (Object/Procedure/Event/Subscriber) and `InsightEdge` (Extends/Calls/Publishes/SubscribesTo/Contains/RelatesTo/Triggers). O(1) node lookup and edge dedup |
| Call graph | `calls/`, `index.rs` | adjacency lists with **both** outgoing and incoming edges (so "callers of X" is O(deg) not O(\|E\|)). Edge kinds DirectCall/EventSubscription/RecordTrigger/IndirectCall |
| Traversal/search | `search.rs` | event tracing, entry-point discovery, DOT/JSON export |
| Helpers | `analysis.rs` | table-impact, TableRelation parsing, record-type matching |
| Discovery | `discovery.rs` | full publisher/subscriber map + orphan subscribers |

The language server keeps the call edges of each workspace file (`calls/rows.rs`, stored by
`al-workspace/src/call_rows.rs`) and rebuilds the call graph from them, reading only the files whose
parse changed. After an edit that changes a file's declarations, the next build compares that
file's declarations with the kept build. Typing often passes through states that lose a declaration
(an open string, `var` typed above a procedure) and ends with the declarations it started with, and
then the build reuses the kept call graph. When the declarations differ, the build is a full one. See
[What the project pass reuses](language-server.md#what-the-project-pass-reuses).

`Insert`, `Modify` and `Delete` on a record variable produce edges to the table's
`OnBefore/OnAfter{Op}Event` and on to their subscribers whatever the `RunTrigger` argument is.
Business Central raises those events either way. `RunTrigger` decides only whether the table's own
`OnInsert`/`OnModify`/`OnDelete` code runs, which is why subscribers test `if not RunTrigger then
exit`. `Validate` produces edges to `OnBefore/OnAfterValidateEvent` the same way, `Rename` to the
Rename events, and `ModifyAll` and `DeleteAll` to the Modify and Delete events. When `RunTrigger`
is true, `Insert`, `Modify`/`ModifyAll` and `Delete`/`DeleteAll` also link to the table's
`OnInsert`, `OnModify` or `OnDelete` trigger. A `RunTrigger` that is not a literal counts as true.
`Rename(true)` and `Validate` get no trigger link. In table code, calls
on `Rec` and `xRec` and a bare record method such as `Modify()` produce the same edges. Member calls
resolve the receiver's declared object type before lookup, and workspace subscribers are connected
after the graph is built. Attribute names are matched case-insensitively, as AL defines them.
A name declared more than once in an object, such as the `OnValidate` trigger of each field or the
overloads of a procedure, is one graph node with the calls of every declaration.
Objects from different packages that share a `(kind, name)` each get their own graph node.
Event traversal detects cycles and holds at most 10,000 nodes across all roots. When the bound
drops a node, `trace_event_chain` sets `truncated: true` on the result and the flat `trace_event`
ends with a step whose `edge_type` is `truncated`.

`TableRelation` values are parsed in both forms: a plain `Customer WHERE(…)` and the conditional
`IF (…) TableA ELSE TableB`, which yields a relation to *every* branch table.

## Analysis catalog

| Analysis | File | Question it answers |
| --- | --- | --- |
| **Impact** | `queries/impact.rs` | "If I change this object/member, what breaks?": extensions, pages/reports sourced from a table, record variables/parameters, callers, TableRelation filters, event subscribers. `--table` groups all consumers of a table. |
| **Table impact** | `insight/analysis.rs` | Record variables, parameters, relations, FlowField `CalcFormula` sources (with their filter fields), source tables, extensions touching a table, grouped by object. |
| **Event tracing** | `insight/search.rs` | `trace` lists all subscribers of an event and follows only the events a subscriber's body actually raises (each publisher of a same-named event is traced independently). `trace --tree` follows the full multi-hop publisher→subscriber→call chain. A node already expanded elsewhere in the traversal is marked `cycle` with its children omitted. That covers both real back-edges and diamond fan-ins, which the flag does not distinguish. |
| **Subscriber/source resolution** | `symbols/events.rs`, `insight/discovery.rs` | Find subscribers of an event. Resolve the publisher behind an `[EventSubscriber]`. Full interception map incl. orphan subscribers. |
| **Suggest event** | `queries/suggest_event.rs` | "What integration events can I subscribe to along this path?" with ready-to-paste `[EventSubscriber(...)]` examples. Flags `partial` when source is unindexed. |
| **Entry points** | `insight/search.rs` | Procedures with no incoming call, subscription, or trigger edge in the **call graph** (test/root-cause candidates). |
| **Dead code** | `queries/dead_code.rs` | Unused procedures, unreferenced fields, orphaned subscribers, with **confidence levels** (high for provably-unreachable locals, medium for public symbols extensions might call, low with reason `reflectiveAccess` for unreferenced fields of a table that a `RecordRef` is opened on through `Open(Database::X)`, `Open(<id>)` or `GetTable(<Record variable>)`). A `RecordRef` opened from a variable has no known table and downgrades nothing. |
| **SQL anti-patterns** | `queries/sql_patterns.rs` | `FindFirst`/`Get`/`CalcFields` in loops, unfiltered `FindSet`: the classic N+1 and table-scan patterns. |
| **Architecture lint** | `queries/arch_lint.rs` | Project rules from `.alarch.json`: naming conventions, forbidden patterns, required properties, max complexity. |
| **Breaking changes** | `queries/breaking_changes.rs` | Cross-version public-surface diff: removed objects/procedures/fields/enum values, signature/return-type changes. |
| **Upgrade report** | `queries/upgrade.rs` | Breaking changes + data-migration hints + obsolete-symbol warnings, with guidance. |
| **Obsolescence** | `queries/obsolescence.rs` | Inventory of `[Obsolete]` symbols with state/reason/tag and caller counts. |
| **Obsolete usage** | `queries/obsolete_usage.rs` | `obsolete --used`: the workspace's calls to obsolete procedures, each with file, range, reason and tag. A call on a package object's variable is matched to its overloads by argument count and argument types. |
| **Package diff** | `queries/package_diff.rs` | `package-diff <old.app> <new.app>`: the changes between two versions of a dependency, kept to the ones the workspace's code uses (`--all` for every change), each with its consumers in `impact`'s row shape. |
| **Free IDs** | `queries/free_ids.rs` | `free-ids`: the next free object ID, table field number or enum ordinal inside `app.json` `idRanges`, counting every workspace object and the package objects inside the same range. Without `--kind` or `--object` it gives a row per object kind with the numbers that kind uses and has free in each range. A table and a page can have the same ID, so the summary gives a range its `capacity` and no used count of its own, and `usedCount` is the sum over the kinds. |
| **Native check** | `queries/native_check.rs` | `native-check`: `AL-NC000` project configuration that cannot be read or parsed, `AL-NC001` duplicate object IDs, `AL-NC002` IDs outside `idRanges`, `AL-NC003` duplicate object names, `AL-NC004` names without a mandatory affix from `AppSourceCop.json`, `AL-NC005` an extension whose target is in neither the workspace nor a loaded package, `AL-NC006` duplicate field or enum value IDs within one object. It runs only when at least one package is loaded, since without the base app every extension of a standard object would be reported. |
| **Data-classification audit** | `queries/audit.rs` | GDPR posture: every table field's `DataClassification` (a field with none inherits the table's) and a risk level. CustomerContent is reported as itself, not as personal data. |
| **Permission audit** | `queries/audit.rs` | Permission-set coverage plus unused object grants (`overBroad`) and granted I/M/D rights without a corresponding observed write (`overGrantedRights`). |
| **Dependency graph** | `queries/deps.rs` | GUID-keyed transitive tree from the typed current `app.json` and loaded `.app` manifests. Implicit dependencies, missing packages, duplicate versions, unsatisfied minimum versions, deterministic JSON/DOT export. |
| **Duplicates** | (daemon `duplicates`) | Repeated AL code blocks (configurable min tokens/similarity, clamped to safe bounds). |
| **Profiler hints** | `queries/profiler_hints.rs` | Map `.alcpuprofile` (Chrome DevTools) hotspots to AL procedure declaration lines, by the `callFrame.url` file URI plus procedure name. |
| **Complexity metrics** | `syntax/complexity.rs` | Cyclomatic + cognitive complexity per procedure with thresholds. |
| **Bulk fixes** | `queries/bulk_fix.rs` | Project-wide: add `ApplicationArea`, add `ToolTip` (from base-app field data), add `DataClassification` (skips FlowFields). Idempotent, dry-run supported. |

### How a few of these work (highlights)

- **Dead code** builds workspace-global call-name and member-access sets once, then checks each file
  **serially** on the calling thread (rayon worker startup made this small, latency-sensitive daemon
  request hang indefinitely on Windows. The path-sorted input keeps output deterministic either way).
  It is quote- and comment-aware so
  `Message('FindFirst()')` and fields inside `/* */` don't create false positives, and it excludes
  event publishers (they're entry points). A call without parentheses counts as a call
  (`Refresh;`, `Total := GetTotal;`, `Rec.Recalculate`, and an expression in a property or a page field
  such as `CaptionClass = GetCaption;`). A procedure named after a keyword (`Code();`) and calls in an
  index or a list (`Kept[Index(No)]`, `in [First()]`) count too. `al-syntax/src/binding.rs` holds the order in which a bare
  name is looked up, and dead code, entry points, the call graph, rename, the test router and the
  interpreter use it. A variable, parameter, field, label or enum value with the name of a procedure is
  no call. When the receiver is unknown, or the source of the record of a page is not available, every
  procedure the name can mean counts as used, so dead code does not offer it for deletion. A procedure
  that only calls itself is an entry point. Orphaned subscribers are reported both when the publisher
  *object* is gone (`publisherRemoved`) and, for codeunit publishers, whose events are all declared
  in source, when the named *event* is gone (`eventRemoved`). Platform events on tables/pages are
  never flagged, since they are declared nowhere.
  Both are reported only when the project and every dependency in `app.json`, direct or through another
  package, is loaded at the version asked for. While one is absent, older than asked for, being indexed
  or unreadable, the subscriber of a publisher that is not found is `publisherUnknown` with low
  confidence, and the note names the dependency and its state, such as
  `Base Application 29.0.0.0 (absent)`. Keep the subscriber and load the package: the next call in the
  same session reads it. `[InternalEvent]` publishers count like integration and business events.
- **SQL scan** is a quote-aware text state machine tracking loop nesting via a block stack, so a
  loop's `end;` pops the loop and a single-statement loop body (`for … do stmt;`) is popped after
  its one statement. Both the parenthesised (`Item.FindFirst()`) and bare (`Item.FindFirst;`) call
  forms are matched. The "unfiltered" state is tracked **per record variable**, so
  `Customer.SetRange(…)` does not suppress the warning for an unrelated `Vendor.FindSet()`. A `SetRange` with only the field (`Customer.SetRange("No.")`) clears that field's filter, so the next `FindSet()` warns again when no field stays filtered. Code in disabled `#if` branches is not scanned. A `var` Record parameter counts as filtered by the caller until it is reset, and a `CalcFields` on a record variable that already called `SetAutoCalcFields` gets no hint.
- **Whole-workspace queries** (dead code, SQL scan, impact, duplicates, complexity, both audits) take
  a coherent snapshot of the indexed sources. A file with a syntax error or no object declaration is
  skipped individually with a warning. Only *incoherence* (an indexed path missing from the parse
  cache, or the workspace changing mid-collection) fails the query, because a partial report there
  would be indistinguishable from a complete one.
- **Impact** on a member (`Object.Member`) binds each workspace occurrence by its receiver: the
  object name itself, a variable declared of that type, or `Rec`/`xRec` inside the object. A file
  where the name matches but nothing binds is still listed, marked `confidence: "low"` with a note,
  rather than asserted as a consumer.
- **Breaking changes** diffs `(kind, name)` maps of a baseline vs current `SymbolEntry` set, comparing
  public methods, fields, and enum values.
- **Profiler analysis** parses Chrome profiles, skips synthetic nodes (`(root)`/`(idle)`/GC),
  and reads node times as the AL extension does. A Sampling profile (`kind` 1) adds `timeDeltas[t]` to the
  self time of node `samples[t]`. Any other profile reads the inclusive time of each node from
  `sampleExecutionTimes` (self time is inclusive minus children). The `profiler-hints`
  command maps supplied procedure hotspots to workspace declarations.
- **Architecture lint** validates `.alarch.json` before running. Naming conventions accept one Rust
  regular expression. Forbidden patterns are case-insensitive literals by default and become Rust
  regular expressions when `"regex": true`. Invalid expressions fail configuration loading instead
  of silently disabling a rule. `pattern` remains an exact, case-insensitive object-kind scope.
  [`schemas/alarch.json`](../../schemas/alarch.json) is the editor schema.

## Microsoft comparison

| Analysis | This project | Microsoft AL extension |
| --- | --- | --- |
| Dead code (with confidence) | ✅ | ❌ |
| Multi-hop event chain trace | ✅ (`trace --tree`) | ❌ |
| SQL anti-pattern scan | ✅ | ❌ (some via 3rd-party analyzers like LinterCop) |
| Impact / table impact | ✅ detailed | partial (find-references only) |
| Breaking-change / upgrade report | ✅ | ❌ |
| Architecture lint (`.alarch.json`) | ✅ | ❌ |
| Obsolescence timeline | ✅ | ❌ |
| Data-classification audit | ✅ | ❌ |
| Dependency graph + conflicts | ✅ (DOT) | ❌ |
| Profiler hotspot → source | ✅ | partial (profiler exists, not this mapping) |
| Bulk property fixes | ✅ (3 ops, project-wide) | partial (per-file quick fixes) |

## Why this approach

These analyses share one graph and one set of parse trees, so adding a new question is cheap and
every answer is fast. Because they live in `queries/`/`insight/` (transport-agnostic), each is a CLI
subcommand with `--json` and a daemon method, so you can gate a build on "no new dead code"
or "no SQL anti-patterns" in CI, and MCP clients can call the same analyses. Deterministic output
makes results safe to diff in CI.

## How to use

By default, `dead-code` reports workspace findings using workspace callers.
Pass `--include-package "Dependency Source"` (daemon `deadCode` parameter
`includePackage`) to count uses from one loaded dependency. Only a use bound to
the specific workspace declaration can remove a finding. The dependency adds
no findings of its own. A missing or ambiguous package name, or a package
without usable original AL source, returns an error.

CLI (all support `--json`, most have a matching *AL: …* Zed task):

```
al-explorer impact <symbol> [--table]      al-explorer dead-code [--include-package <name>]
al-explorer trace <event> [--depth N] [--tree]   al-explorer subscribers <event>
al-explorer suggest-event --object|--procedure|--table|--field|--event <x>
al-explorer entrypoints      al-explorer intercept      al-explorer graph --format json|dot
al-explorer sql-scan         al-explorer arch-lint      al-explorer duplicates
al-explorer breaking --baseline-app <old.app>
al-explorer upgrade --baseline-app <old.app>             al-explorer obsolete [--used]
al-explorer package-diff <old.app> <new.app> [--all]     al-explorer free-ids [--kind K | --object NAME]
al-explorer native-check
al-explorer audit-data       al-explorer permission-audit
al-explorer deps             al-explorer deps-graph     al-explorer metrics [--all]
al-explorer profiler-hints [Object.Procedure ...]
al-explorer add-application-area | add-tooltips | add-data-classification [--dry-run]
```

MCP exposes the complete shared dispatcher through `al_call`, including every analysis above. Common
agent workflows also have descriptive aliases such as `al_impact`, `al_deadcode`, `al_sqlscan`,
`al_entrypoints`, and `al_trace_event` (see [ai-mcp](./ai-mcp.md)). The aliases are conveniences, not
an MCP allow-list. The TUI surfaces event chains, call-graph/impact, and profiler views interactively
(see [cli-and-tui](./cli-and-tui.md)).

## Compatibility boundaries

- `breaking` and `upgrade` require `--baseline-app <old.app>` for a cross-version result. Without a
  baseline they explicitly report that the comparison was not evaluated.
- Call sites inside a package come from the AL source the package embeds. A package without
  embedded source contributes declarations and no call sites.
- Four conservative table/page layering rules are enabled by default. `.alarch.json` adds
  project-specific literal or regex-backed rules.
- Permission over-grant analysis cannot prove dynamic `RecordRef`/`FieldRef` writes, unresolved
  interface dispatch, or writes inside dependency packages without source bodies.
- Profiler data that is not a Sampling profile and lacks `samples` and `sampleExecutionTimes` falls back to the legacy hit-count estimate.
