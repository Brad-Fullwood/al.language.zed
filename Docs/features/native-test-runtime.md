# Native Test Runtime

**Modules:** `crates/al-runtime/src/` (interpreter), `crates/al-test/src/` (routing/execution),
`crates/al-snapshot/src/`. **Status:** 🟢 pure logic and the supported workspace-record subset run
natively. Tests that need platform behavior are classified `liveBc` and skipped unless live execution is enabled.

A native AL interpreter runs a supported subset of AL test codeunits with no .NET runtime and no
live Business Central server. Tests that need platform semantics are routed to `liveBc`.

## Pipeline

```
discover [Test] tests ──► router classifies each test ──► backend executes ──► JUnit/Cobertura + history
                          Interp / InterpRecord / LiveBc / Snapshot
```

- **Interp** tests (pure logic) run locally on the Rust interpreter.
- **InterpRecord** tests run locally with an isolated in-memory database when every referenced table
  is defined in the workspace and every operation is in the supported record subset.
- **LiveBc** runs platform-dependent tests through Business Central's SignalR
  `/dev/TestRunnerHub`. Publish the matching app first. The runner opens one
  session per codeunit and requests the selected methods once each.
- **Snapshot** records variables at explicit breakpoints while one live test runs.
  Replay runs the recorded method again. Validation and file comparison work offline.

### Opting in to live execution

Use a trusted project, a sandbox launch configuration and a matching registered
tenant. Pass `--live --tenant <guid>` to `test-run` or `test-run-all`, or set
`live: true` and supply the tenant to MCP. Supply a purpose for a customer tenant.
Without opt-in, local tests still run and the summary counts every live skip.
The Run Test lens uses `al.runLiveTests` (off by default) and refuses production.
The CLI also refuses production unless you explicitly pass `--allow-production`.

Use `--company` to override the configured company. The default whole-run limit
is 30 minutes. Set `--live-timeout-ms` to shorten it. A timeout or client
disconnect requests `StopTestExecution` and closes the connection, each with
a two-second limit. BC can finish a method already in progress. A disconnect
does not guarantee rollback.

A failed assertion exits 1. A selection where nothing ran exits 4. Timeout,
lost connection and missing transport exit 5, 6 and 7 respectively. Inspect
`failureKind` in JSON for individual methods. A live run can change server data.

## The interpreter (`crates/al-runtime`)

The tree-walking interpreter executes tree-sitter AL trees on a thread with a 64 MiB stack. It caps
call depth at 512 frames and statement and expression nesting at 2560 levels each. It checks for
cancellation and the deadline at each loop iteration, and for cancellation at each element a
comparison or a List search visits. A test that exceeds a cap fails with a
`Not supported by the local runtime:` error, which `asserterror` does not catch, and the call cap
message suggests a live BC run. One Text, Code or TextBuilder
value holds at most 64 MiB, and one List, Dictionary or array at most 1,000,000 elements. The
Lists, Dictionaries, arrays, TextBuilders and JSON values of one test hold at most 256 MiB together:
a List or Dictionary element counts 56 bytes and the bytes of the text it holds from when it is
added until it is removed or its List or Dictionary is dropped, a TextBuilder counts its text, an
array element counts the text assigned to it until the test ends or another text replaces it, and
a JSON node counts until the test ends. An operation that would grow a value past one of these
limits is an AL error that fails the test.

**Values (`interpreter/value.rs`):** Integer, BigInteger, Decimal, Boolean, Char, Text, Code,
TextBuilder, Date/Time/DateTime/Duration, Guid, Option, Variant, Record, RecordRef, Codeunit, Array,
List, Dict, Blob, the four JSON types, and Null/Empty/ErrorInfo. Variant ordering is stable because
values can be map keys. `Label` declarations bind to their text.

**Statements (`interpreter/eval_stmt.rs`):** blocks, `if`/`else`, `while`, `for` (up/down), `foreach`,
`repeat until`, `case of`, normal and compound assignment, expression statements, `exit`, `break`,
`continue`, and `asserterror`. The `for` loop variable can be a quoted name (`"My Index"`) or a name
that is also a keyword (`Value`), as in `foreach`.

**Try methods:** a call to a `[TryFunction]` procedure whose value is used (`if TryCheck() then`,
`Ok := TryCheck()`, an argument or `exit(TryCheck())`) returns true when the procedure completes. An
error inside it makes the call return false and sets the text `GetLastErrorText` returns. Database
writes made before the error stay, and so do the values assigned to `var` parameters. A call that
succeeds leaves the last error text as it was. Called as a statement, the error reaches the caller.
An error of the local runtime itself (a timeout, a cancel, or AL it does not implement) is not
caught.

**Expressions (`interpreter/eval_expr/`):** literals (including Date/Time/BigInteger), identifiers
(case-insensitive, and a quoted name such as `"Line No."` by its text inside the quotes), unary and
binary operators with the documented AL precedence and left associativity, inclusive ranges and
`in [...]` sets, workspace-enum scope access with declared ordinals, member calls, and string
concatenation. `MaxStrLen` retains `Text[N]` / `Code[N]`
declaration capacity. Array variables (`array[N] of T`) are bound with N default elements, and
`A[i]` reads and writes them with bounds checks. `Txt[i]` reads and writes one character of a Text
or Code. A call chain such as `S.Trim().ToUpper()` or `S.Split(',').Count()` runs every step, each
on the value the previous step returned.

**Dispatch (`interpreter/dispatch/`):** a call on an object tries the object's native stub, then
the workspace procedures found through the file index. A bare call tries the built-in globals, then
the running object's procedures, and does not reach a stub library. Calls work in statement and
expression position, through explicit object receivers and `Codeunit <Subtype>` variables. A `var`
scalar parameter writes its value back to a variable, a record field such as `Rec.Name`, or an
array element or Text character such as `A[i]`, whose index is read once before the call. Any other
`var` argument, such as a literal, is an error. An overloaded procedure runs the declaration whose
parameter count and types take the arguments, and a `Record` or `Codeunit` parameter takes only
its own table or object. When several declarations fit, the one with the most arguments of exactly
the declared type runs, then the first declared, and when none fits the call fails with
`no overload of 'X' takes these arguments`. A codeunit variable keeps its own globals between
calls made on it, a `SingleInstance` codeunit has one instance for the test's whole lifecycle
(initialize through cleanup), and an event subscriber runs on a fresh instance of its codeunit each
time it fires, unless that codeunit is `SingleInstance`. A label is a constant, so a table or
helper codeunit whose only globals are labels runs the same as one with none. The global builtin
catalog covers `Error`/`Message`-class dialogs,
`StrSubstNo`/`Format` (the default rendering, XML format 9, numbered standard formats 1 to 4 and
picture strings such as `<Precision,2:2><Standard Format,0>` or `<Year4>-<Month,2>-<Day,2>`, with
the length argument, and thousands grouped as BC's standard format groups them, so
`Format(1234567)` is `1,234,567`), `CreateGuid`/`IsNullGuid`, string functions
(`StrLen`, `CopyStr`, `StrPos`, `DelChr`, `DelStr`, `ConvertStr`, `PadStr`, `SelectStr`, `IncStr`,
`LowerCase`/`UpperCase`, `IndexOf`, `MaxStrLen`), math (`Abs`, `Round` with the `'='`/`'<'`/`'>'`
directions, where `'='` takes a midpoint away from zero as BC does, `Power`, `Maximum`,
`Minimum`), `ArrayLen`, date/time (`Today`, `Time`, `CurrentDateTime`, `CreateDateTime`,
`Date2DMY`, `Date2DWY` with ISO week and year, `DMY2Date`, `DT2Date`, `DT2Time`, `CalcDate` with
D/W/M/Q/Y terms, C periods, month-end clamping and weekdays `WD1` (Monday) through
`WD7` (Sunday), `WorkDate` with the session default of today),
`Evaluate` (writes back to its `var` argument, returns false in an expression and raises as a
statement), deterministic `Random`/`Randomize`, `Clear`, and `GetLastErrorText`/`ClearLastError`
wired to `asserterror` and try method capture. `Clear` sets a variable to its type's default. A codeunit variable
gets a new instance, a JSON variable refers to a new empty node, and a record gets a new view with
its fields, filters and table globals reset. The table's rows stay, and a temporary record's rows go
with its old view. `supports_global_builtin` is the shared safe list: the test router sends bare
global calls outside it to live BC.

For Duration, `<Standard Format,1>` and `<Standard Format,2>` use the same
rendering as numbered formats 1 and 2. For 90 minutes these give
`1 hour 30 minutes` and `1 2 30 5`. Format 2 only recognises the codes for
one hour and plural minutes. Any unsupported component stops the operation.

`CalcDate` and `Evaluate` accept signed weekday terms in a date formula.
`<WD2>` selects the next Tuesday and `<-WD2>` the previous Tuesday.
If the starting date is a Tuesday, either formula moves a full week.

Instance methods that run locally:

- `Text`: `Contains`, `StartsWith`, `EndsWith`, `IndexOf`, `LastIndexOf`, `Replace`, `Split`,
  `Substring`, `Trim`/`TrimStart`/`TrimEnd`, `ToLower`/`ToUpper`, `PadLeft`/`PadRight`, `Remove`.
- `List`: `Add`, `AddRange`, `Get` (including `Get(index, var value)`), `GetRange`, `Set`
  (including `Set(index, value, var old)`), `Insert`, `Remove`, `RemoveAt`, `RemoveRange`,
  `Reverse`, `Count`, `Contains`, `IndexOf`, `LastIndexOf`. An element argument is converted to
  the declared element type, so `L.Add('abc')` on a `List of [Code[20]]` stores `ABC` and
  `L.Contains('abc')` finds it. `AddRange` with one List argument adds that list's elements to a
  `List of [T]`, and adds the list as one element to a list of lists. `RemoveRange` on a range out
  of bounds returns false where its result is read and raises as a statement. A test that calls
  the `var` form of `GetRange` routes to live BC.
- `Dictionary`: `Add`, `Get` (including `Get(key, var value)`), `Set` (including
  `Set(key, value, var old)`), `Remove`, `ContainsKey`, `Count`, `Keys`, `Values`. A key argument
  is converted to the declared key type, so `'abc'` is the key `ABC` of a
  `Dictionary of [Code[20], Integer]`. `Keys` returns a list of the key type and `Values` a list
  of the value type. The local runtime keeps the keys in insertion order. BC documents no order.
  `Get(key, var value)` on a missing key returns false where its result is read and raises
  `The given key was not present in the dictionary.` as a statement, as `Get(key)` does.
- `List`, `Dictionary` and `TextBuilder` are references, as in AL: assigning one, or passing it
  without `var`, shares it. `GetRange(1, L.Count())` makes a copy of a list.
- `TextBuilder`: `Append`, `AppendLine` (CRLF), `Length`, `ToText`, `Clear`, `Insert`, `Remove`,
  `Replace`, changing the builder in place.
- JSON: `JsonObject`, `JsonArray`, `JsonToken` and `JsonValue` are references, as in AL. `B := A`
  shares one node, a token from `Get` changes its parent, and `ReadFrom` gives the variable a new
  node and leaves the old one where it was, so an alias made before the `ReadFrom` still sees the
  old value. `Add`, `Insert`, `Set` and `Replace` add a copy of a value that already sits in an
  object or array, and of the container itself or a value that holds it (`JA.Add(JA)`), so a JSON
  value never holds itself. `WriteTo`, `Clone` and the copy `Add` makes fail with an error on a value
  nested more than 10,000 levels deep. Objects support `Add`, `Get`, `Contains`, `Remove`, `Replace`, `Keys`, `Values` and the
  typed getters, where `GetText`, `GetInteger` and the rest honour a second `DefaultIfNotFound`
  argument. Arrays support `Add`, `Get` (0-based), `Count`, `Insert`, `Set`, `RemoveAt`, `IndexOf`.
  Tokens support `IsObject`/`AsObject` and the like. Values support `AsText`, `AsInteger`,
  `AsDecimal`, `AsBoolean`, `IsNull`, `SetValue`. All four read and write text (`ReadFrom`, compact
  `WriteTo`). `SelectToken` follows `$.a.b[0]` paths, `[?(...)]` filters (comparisons, existence,
  `&&`, `||`, `@` and `$` paths), `..` and `*`, and fails unless exactly one token matches. A slice,
  a union, a regular expression or a grouped filter is not supported, and a literal path that uses
  one routes the test to live BC. A failed `Get`, `ReadFrom`, `SelectToken`, `Add`, `Replace`,
  `Insert`, `Set` or `RemoveAt` raises an error where the call is a statement and returns false
  where its result is read, as BC's own JSON methods do.
- Enums: an `Enum "Type"` variable starts at ordinal 0 and formats as that ordinal's member name.
  `AsInteger`, `Names` and `Ordinals` run on a value, and `FromInteger`, `Names` and `Ordinals` on
  the type (`Enum::Colour.FromInteger(3)`). The router keeps these calls local for workspace enums
  and sends calls on enums declared only in a dependency to live BC.

**Native test libraries (`stubs/`):** Library Assert, Library - Variable Storage, Library Random, and
Any. Library Assert covers `IsTrue`, `IsFalse`, `AreEqual`, `AreNotEqual`, `AreNearlyEqual`, `Fail`
and `ExpectedError`, which checks the last error text after `asserterror`. `RecordIsEmpty`,
`RecordIsNotEmpty` and `TableIsEmpty` need a RecordRef over the record store and route to live BC.
Randomness is seedable. Thread-local state is reset between test methods.

## Workspace-record runtime

`Value::Record` handles connect through `interpreter/records/` to the BTreeMap-backed
`mock::record::MockRecord` store. Record variables for the same table share a physical table inside
one test, while each variable keeps its own filter set, iteration cursor, and field buffer (BC's
per-variable view semantics). The complete store is discarded before the next test. A temporary
record variable (`Record "Sales Line" temporary`) has a store of its own, and passing it by value
copies the rows it holds.

Supported behavior:

- Workspace table metadata supplies field numbers, field types, and primary keys. Fields never
  assigned read back as their typed zero value (0 / '' / false / 0D), match zero filters and sort
  as that zero, so a row after `Init` sorts with the rows that hold zero.
- Init/Get/Insert/Modify/Delete (`Get` with fewer values than key fields, or none, fills the
  rest with their defaults, as BC does), field reads/writes, Find/FindSet/FindFirst/FindLast/Next,
  `Find` with no argument as `Find('=')`, and a `Find` string of `=`, `>` and `<` tried in the order
  written, where `>` and `<` are the next and previous record in the current sort order, with BC
  statement/expression semantics (a statement-position `Get`/`Find*` miss raises, `if Rec.Get`
  yields false, and `if Rec.Insert() then` takes the false branch on a duplicate key).
- `Next` steps from the buffer. After `Get` it moves from the row `Get` loaded, in the current key
  and under the current filters, also when that row is outside the filters. In a loop it sees the
  rows as they are now: a row another variable deletes or moves out of the filters is skipped, a
  row inserted after the current place is visited, and after a Modify of a key field the step
  starts from the row's new place. A `Next` that cannot move returns 0 and leaves the buffer as it
  was.
- A record method or table procedure written without parentheses (`R.Insert;`,
  `if R.FindFirst then`, `exit(R.Count)`) runs as the call. A table procedure comes before a field
  of the same name, and the field before a record method.
- A procedure of the running object written without parentheses (`Refresh;`, `Total := GetTotal;`,
  `this.Refresh;`) runs as the call, and an error in it reaches the caller. A local variable or
  parameter of the same name comes first.
- Code primary keys are caseless and Integer/Decimal key values unify.
- SetRange/SetFilter (descending `%N` substitution so `%10` is safe), Count/CountApprox/IsEmpty,
  Reset/SetCurrentKey, Ascending (reverse iteration over the current key, restored by Reset),
  DeleteAll and ModifyAll (the value is coerced to the field's type, and a primary-key field is
  refused). Each row runs through the same OnBefore/OnAfter events as Delete or Modify, and its
  trigger when `RunTrigger` is true, whenever the table has a subscriber to that event or a trigger
  RunTrigger would run. Otherwise both write every matching row in one pass. The rows' triggers
  share one copy of the table's globals, which starts from their defaults, and the record's own
  globals come back when DeleteAll or ModifyAll returns.
- BC-style comparisons, ranges, union/intersection, wildcards, and BC filter case rules:
  unprefixed Text patterns match case-sensitively, the `@` prefix makes a pattern
  case-insensitive, and Code cells always compare caselessly.
- CalcFields for Sum/Average/Min/Max/Count/Exist/Lookup FlowFields with CONST/FIELD/FILTER clauses
  (including Boolean CONST values), and CalcSums, which totals each named field over the rows the
  current filters select. A FlowField reads as its typed zero value until CalcFields calculates it
  on that view. A value assigned in code reads back until the next read of the record. Insert and
  Modify keep it in the buffer and do not store it. Init, Get, Find and Next clear the calculation
  and the assigned value. A temporary record differs, as in BC: Insert sets each FlowField to zero
  and stores zero, Modify stores the assigned or calculated value, and later reads return the
  stored value. A filter on a FlowField tests the value calculated for each row, with `FIELD()`
  read from that row, and ignores any stored value. A leading minus (`-Sum(...)`) negates Sum,
  Average, Min and Max, inverts Exist and has no effect on Lookup, as in BC. `-Count`, `Linked`
  and a formula the local parser does not read raise the unsupported error described below when
  calculated or filtered, and the rest of the table still works. SetAutoCalcFields has no local
  support and selects LiveBc.
- Rename (the full new primary key, written with the rest of the buffer), TestField (empty, or a
  given value), IsTemporary. As in BC, a rename updates every field whose plain TableRelation names
  the renamed table's single-field key. A test that renames a table named by a conditional or
  filtered relation, or by a relation to part of a composite key, routes to live BC.
- Table code runs on its record, which is the implicit `Rec`: `Validate` assigns the field, checks
  a plain TableRelation to a workspace table and runs the field's OnValidate with the record as it
  was as `xRec`. `Insert(true)`, `Modify(true)` and `Delete(true)` run OnInsert, OnModify and
  OnDelete first, and `Rename` runs OnRename, which like the rename events gets the new key in
  `Rec` and the row as stored as `xRec`. `Member.Deposit(7)` runs the table's procedure on
  `Member`'s buffer. Inside table code a bare field name reads and writes `Rec`, and a bare record
  method (`TestField(Name)`) acts on it. A record variable keeps its table's globals between the
  table code calls made on it, so a setter such as `SetHideValidationDialog` reaches the trigger
  that reads the flag, and `Reset` sets those globals back to their defaults.
- Events: calling an `[IntegrationEvent]`, `[BusinessEvent]` or `[InternalEvent]` publisher runs
  every workspace subscriber bound to it (by object name or ID), binding arguments by parameter
  name with `var` values flowing back. A publisher whose `IncludeSender` argument is true passes
  `Sender`. From a codeunit it is the running instance, so a call on `Sender` reads and changes
  the publisher's globals. From a table procedure it is the record the procedure runs on, so a
  write to a `var Sender` changes that record. Insert, Modify, Delete and Rename raise the table's
  OnBefore/OnAfter events and Validate its OnBefore/OnAfterValidateEvent, whatever `RunTrigger`
  says, and DeleteAll and ModifyAll raise the same Delete or Modify events for every row they
  touch. Subscribers in an `EventSubscriberInstance = Manual` codeunit are skipped. A test that
  calls `BindSubscription` routes to live BC.

PureLogic and WithRecords are runtime modes the interpreter enforces. If routing misses a record
access, PureLogic fails with a capability error instead of running it against the record store.

## Orchestration (`crates/al-test`)

- **Discovery:** codeunits with `Subtype = Test` or `[Test]` procedures are found without BC.
  `[TestInitialize]`, `[TestCleanup]`, and each test's `[HandlerFunctions(...)]` are retained as
  execution metadata rather than listed as independent tests.
- **Repeated runs** reuse discovery, the procedure catalog and the workspace graph while the
  workspace generation, call graph revision and dependency package fingerprint still match.
  The router shares the node table and replays workspace calls without adding package call edges.
  It evaluates decisions and reasons again for the requested tests each time.
- **Routing:** syntax-aware classification follows the fully resolved transitive workspace call,
  trigger, interface, and event graph, including `Rename`, `DeleteAll`, `ModifyAll`, and the record
  calls table code makes through `Rec`, `xRec` or a bare method, so a reachable event subscriber on
  any of them is classified like any other reachable code. Calls on typed collections are told
  apart from record calls. A member of a record variable written without parentheses that is not
  a field of its table (`R.LockTable;`) is classified as the method call it is, so an unsupported
  method selects LiveBc as `R.LockTable();` does. A member of a codeunit or interface variable
  written without parentheses (`Lib.Restore;`) takes the rule of the call with them, so a codeunit
  the workspace does not declare, a method it lacks and any interface method select LiveBc, while
  a workspace method or a method a native stub answers stays local. Supported workspace records
  select InterpRecord.
  A reachable `SingleInstance` codeunit with variable globals still selects LiveBc unless it is the
  test's own codeunit, because its state outlives one test on BC while the local run starts each
  test afresh. Dependency bodies without native stubs and all other platform-bound behavior select
  LiveBc with file/line reasons.
- **Whole codeunits:** a codeunit runs locally only when every discovered test is local. Mixed
  Interp/InterpRecord codeunits use WithRecords. Any LiveBc method keeps the whole codeunit on BC.
- **Selection:** a request is matched with the workspace once (`al-test/src/selection.rs`), and
  routing, both backends, the summaries, history, JUnit, coverage and mutation testing read that
  match. A codeunit named without a method runs every test it declares, also when the request names
  one of its methods too. Names compare as AL names, without quotes and in any case, and the answer
  uses the declared spelling. A name the codeunit does not declare fails. Codeunits are reported in
  the order the request names them, and each test of a codeunit that needs BC is skipped by name.
- **Codeunits without a local test:** an ID that no object declares, and a codeunit that is not a
  test codeunit, are errors, and the valid codeunits of that request do not run either. A test
  codeunit that only a symbol package declares is skipped with the package named. A test of the
  project that needs BC keeps the plain skip message.
- **Entry points:** single-codeunit, batch, automatic/MCP, and TUI runs use the same router.
- **Backends:** InterpMode executes the test bodies with per-test deadlines (30 s by default) and
  parallel codeunit support. A test body still running 5 s after its deadline fails with a message
  saying the runner stopped waiting for it, and the run goes on to the next test. The runner then
  raises the test's cancel flag, so the body stops at its next check. LiveBcMode makes no
  call to BC. It reports each test routed to it as skipped.
- **Codeunits at once:** a local run executes one codeunit after the other, and `--parallel` runs up to
  four at once. Logic tests and record tests of one request share that ceiling. The results have the
  same order and the same coverage either way. Cancelling the MCP call ends the run, also in the
  middle of a test. A request from the command line runs to its end when the client leaves. A test body
  that does not stop after its deadline keeps its thread without counting towards the four.
- **Lifecycle/handlers:** initialize, test, and cleanup share one per-test record context. Cleanup
  always runs. MessageHandler, ConfirmHandler, StrMenuHandler, and HyperlinkHandler execute locally
  (including `var Reply`/`var Choice` write-back), while handlers requiring real page, report,
  notification, request-page, or client state route to live BC.
- **Results:** Pass/Fail/Skip, JUnit XML (validates against the Jenkins xunit plugin `junit-10.xsd`, fixture in `crates/al-test/tests/fixtures`: assertion failures are `<failure>`, timeouts and infrastructure failures are `<error>`), Cobertura, and append-only NDJSON history capped at 1000
  records per codeunit/method. The dynamic Cobertura document reports `lines-covered` but no
  `line-rate` (it carries `line-coverage="unavailable"`), because the interpreter records the lines
  that ran and not the lines that could have run. Branch and MC/DC rates have real denominators.

## Coverage and mutation testing

`queries/test_coverage.rs` provides conservative qualified, transitive call-graph coverage across
direct calls, receiver-resolved member calls, events/triggers, `Codeunit.Run`, and interface
dispatch. Same-named objects are tracked independently. An overload target that cannot be selected
unambiguously is returned in `unresolvedCalls` and is not credited. Interpreter runs can also
collect dynamic executed-statement and control-flow path coverage with `--coverage`: IF sides,
individual CASE arms plus ELSE/no-match, loop entry/natural-exit decisions, and condition-level
MC/DC for compound IF/WHILE/REPEAT decisions. Condition vectors and outcomes come from the original
evaluation, so coverage does not repeat calls or other side effects. Daemon JSON retains the observed
vectors, and Cobertura includes per-condition MC/DC evidence and totals.

Mutation testing targets executable bodies in the production files that tests reach. It first runs the unmutated suite and stops without a score if any test fails. Codeunits with `Subtype = Test` are not mutated unless named with `--files`.
It covers conditional boundaries and whole-condition negation, comparison/logical/arithmetic
operator swaps, unary `not` removal, Boolean/text literals, and checked integer ±1. Mutants execute
against the affected tests on both local interpreter tiers and run concurrently with stable result
ordering when `--parallel` is set. Every survivor carries a reason. Mutants with no locally runnable
affected test are listed but not scored.

## Builtins checked against a server

`crates/al-runtime/tests/fixtures/builtins_server.txt` holds 374 results of builtin calls recorded
on a Business Central server (platform 29.1, session language 1033, English United States). Each
row is one AL procedure, its statements and the outcome: the text the procedure built, or the error
text. `builtin_replay_tests.rs` runs every row through the interpreter and compares the outcome.
Error codes are not compared, only the text.

`crates/al-runtime/tests/fixtures/builtins_open.txt` lists the rows that still differ, each with the
reason, and the builtins with no server row. The replay test fails on a row that differs and is not
listed, on a listed row that now matches, and on a dispatched builtin with neither a row nor a
listing. The rows were recorded in language 1033, so they say nothing about the Format and Evaluate
results of another language.

## Microsoft comparison

| Aspect | This project | Microsoft AL extension |
| --- | --- | --- |
| Pure-logic test execution | ✅ locally, no BC server | ❌ live BC required |
| Supported workspace-record tests | ✅ locally, no BC server | ❌ live BC required |
| Test discovery | static, BC-free | requires the toolchain |
| Routing transparency | `test-classify` explains every decision | n/a |
| Reproducible randomness | seeded native implementation | BC runtime |
| JUnit / coverage | static + opt-in dynamic local coverage | results require BC |
| Mutation testing | ✅ interpreter-routed, optionally parallel. Runs the unmutated suite first and refuses (no score, nonzero exit) when a test fails. Skips `Subtype = Test` codeunits unless `--files` names them | ❌ |
| Base-app DB/HTTP/UI/report behavior | live BC | live BC |

## How to use

```
al-explorer tests
al-explorer test-run <id> [--method <m>] [--live --tenant <guid> [--config <name>]]
al-explorer test-run-all [--parallel] [--timeout-ms N] [--coverage]
    [--junit-out P] [--cobertura-out P] [--filter G]
al-explorer test-coverage        al-explorer test-classify    al-explorer test-results
al-explorer test-affected <files...>    al-explorer test-mutate [--files ...] [--parallel]
al-explorer test-snapshot validate <snapshot>
al-explorer test-snapshot diff <baseline> <actual>
al-explorer test-snapshot capture --tenant <guid> <codeunit-id> <codeunit-name> <method> \
    --bc-version <version> --breakpoint <file:line> --output <snapshot>
al-explorer test-snapshot replay --tenant <guid> <snapshot> --bc-version <current-version> [--config <name>]
```

`test-run-all --filter` is a case-insensitive method-name glob (`*` matches zero or more
characters). Whole-codeunit targets are expanded before routing, so summaries and routing metadata
contain only selected methods and a filter that matches nothing does not contact live BC.

`--junit-out` and `--cobertura-out` are paths inside the project. Both are checked before a test
runs, and two names for one file are refused. After the run each report is written in full to a
hidden temp file beside its path, then the files are renamed over the earlier reports. A full disk or
an ended process during the write leaves the earlier reports as they were. When a rename fails after
another one worked, the error lists the replaced and the unchanged files. The results are in the
history (`test-results`) in both cases. A replaced report keeps its permissions.

MCP `al_runtests` maps to `tests.run_auto`: pure logic and supported workspace records run locally.
By default the remaining tests are skipped without a launch configuration.
The result includes a
`routing` entry per test method with the classifier decision, the actual codeunit backend,
`runsLocally`, a short execution note, and reasons with their source locations. If live-BC configuration is
missing, the MCP error still includes the classifications so an agent can separate runnable local
tests from blocked server tests.

## Limitations

- Record execution requires workspace table definitions. Tables declaring FlowFilters, Linked
  formulas, or permission behavior are detected before execution and routed to live BC. A table's
  triggers and procedures run locally and are classified like any reachable code. `Validate` on a
  field whose TableRelation is conditional or points outside the workspace routes to live BC.
  Transactions, locking, RecordRef/FieldRef, unsupported record APIs, and dependency-only table
  schemas likewise remain live-BC behavior. The native runtime does not approximate them.
- MessageHandler, ConfirmHandler, StrMenuHandler, and HyperlinkHandler are native. ModalPageHandler,
  PageHandler, ReportHandler, RequestPageHandler, SendNotificationHandler, and other handlers that
  require live platform objects route to BC.
- Workspace enum ordinals are exact. Dependency-only enum values route to live BC because package
  symbols do not provide executable source through the interpreter's source catalog.
- Global functions outside `supports_global_builtin` route the test to live BC.
  `Format` renders as a language 1033 server does: a Date as `MM/DD/YY`, a Time as ` 1:30:01 PM`,
  a Decimal with `,` thousands and an Integer without them.
  A picture component it does not know, or one that does not fit the value's type, fails with an
  error instead of being ignored.
- `MaxStrLen` is exact for bounded `Text[N]` and `Code[N]` variables and parameters. Unbounded text
  and computed expressions have no finite declaration capacity in the native value model.
- Live capture uses the native debugger and test runner. It records variables at
  configured breakpoints and fails if BC rejects a breakpoint or the test hits none.
  Capture and replay require explicit BC-version metadata because the debug hub does not report it.
  Replay requires the recorded codeunit and method to resolve uniquely in the current workspace,
  recreates the recorded breakpoint conditions, and compares by project-relative file/line rather
  than the debug server's session-local breakpoint IDs. Validation and file-to-file diff remain
  BC-free.

Routing to live BC is by design for platform behavior the native runner does not implement. AL that
routes locally but reaches a construct the interpreter lacks fails the test with a message that
starts `Not supported by the local runtime:` and names the construct. `asserterror` does not catch
that error, so a test that expects an error does not pass on a gap. The differences from BC that
remain in local runs are listed in [current limitations](../current-limitations.md#native-test-runtime).

`make live-bc-contracts` checks publish, the DAP control loop, snapshot debugging, profiling and the symbol download
against a tenant and environment you supply. It also runs the live tests, hits a test breakpoint and checks matching and divergent replays. The profile ends with a count of the steps passed, skipped and failed. Its harness test is marked ignored,
so a plain `cargo test` run does not count it as a pass.
