# Testing the al-bc plugin

## How these runs were made

Each question ran as a separate headless Claude Code session on
`claude-haiku-4-5-20251001`:

```bash
cd <fixture>
claude --plugin-dir <repo>/plugin \
       --permission-mode bypassPermissions \
       --model claude-haiku-4-5-20251001 \
       --output-format stream-json --verbose \
       -p "<question>"
```

Haiku is the floor. A skill that a Haiku session reaches for and uses correctly
will trigger on the larger models too.

The tool column lists the plugin surfaces the session used. Every `al-explorer`
call below went through `plugin/scripts/al-bin.sh`.

## Fixture

`crates/al-test-harness/data/test_al_project`, copied to a scratch directory so
the runs leave no daemon state in the repository, with one file added:
`src/WorkOrderSubscribers.Codeunit.al`, a codeunit that subscribes to the
fixture's `OnAfterProcess` and `OnBeforeProcess` events. The fixture ships no
`[EventSubscriber]` at all, so the subscriber question had no answer to find
without it.

The fixture has no `.alpackages`, so it cannot exercise a base-app lookup.
Question 4 reads a workspace procedure instead. The numbers for packages below
are measured directly against the project Round 6 built for that (see its
entry under Results): `al-explorer new` plus `download-symbols --source
nuget`, Base Application 28.0.46665.48632 from the public feed.

| Call | Bytes | The flag that replaced the `jq` projection |
| --- | --- | --- |
| `by-id codeunit 80` | 547,004 | `--fields kind,id,name,package` |
| `by-id table 18` | 193,721 | `--fields fields` |
| `composed table Item` | 519,307 | `--limit 20 --fields name,package,fields` |
| `suggest-event --table Item` | 480,859 | `--limit 8` |
| `impact Item` | 332,767 | `--scope workspace` |
| `source "Sales-Post"` | 154,789 | `--list-procedures`, then `--procedure` |
| `source "Sales-Post" --procedure RunWithCheck` | 424 | read whole |
| `trace OnAfterPostSalesDoc` | 310 | read whole |

The last three rows are far smaller than the numbers this section used to
carry (837,509, 4,758 and 842 bytes), because those older figures came from a
project with real AL source behind it. The public NuGet feed does not ship
source for Base Application: every object comes back `generated_outline`,
signature only, no procedure bodies. `source "Sales-Post"` and `trace` still
return every signature and every graph edge the package can supply, so the
three affected rows measure the true ceiling for a package built this way.
A project built by downloading symbols from a licensed BC tenant
(`--source server`) would carry embedded source and larger numbers here.

## Results

Round 3 is the state before the daemon gained `limit`, `offset`, `fields`,
`scope`, `source --list-procedures`, `location` and `free-ids`. Round 4 is the
same seven questions after. Bytes are the tool results the session pulled into
its context, summed across the run.

| # | Question | Skill or agent | Round 3 calls | Round 4 calls | R3 bytes | R4 bytes |
| --- | --- | --- | --- | --- | ---: | ---: |
| 1 | Where is the Work Order Staging table defined and what fields does it have? | `bc-symbol-lookup` | `search`, then `grep -rln 'table 50130'` for the path | `search`, `location` | 4,107 | 2,370 |
| 2 | Who calls the SchedulePost procedure on the Work Order Helper codeunit? | `bc-impact-check` via `bc-symbol-scout` | `search`, `impact` through a workspace `jq` filter | `search`, `impact --scope workspace`, `location`, `Read` | 6,822 | 4,646 |
| 3 | Who subscribes to the OnAfterProcess event? | `bc-event-map` | `trace OnAfterProcess` | `subscribers OnAfterProcess` | 1,204 | 400 |
| 4 | Show me the source of the InsertJournalLine procedure in the Work Order Post Task codeunit. | `bc-base-app-source` | `search`, `source --procedure` | `search`, `source --procedure` | 3,110 | 3,148 |
| 5 | What would changing the Amount field on the Work Order Staging table affect? | `bc-symbol-scout` agent | `search`, `impact`, then several `source --procedure` calls | `search`, `impact --scope workspace` | 9,634 | 2,889 |
| 6 | I want to add a new table to this extension. What is the next free table object ID? | `bc-object-id-allocator` | `jq .idRanges app.json`, `grep`, `seq \| grep -vxFf` | `free-ids --kind table` | 1,890 | 278 |
| 7 | Audit this extension before I deploy it. What problems does it have? | `bc-workspace-health` | `native-check`, `sql-scan`, `dead-code`, `arch-lint`, `audit-data`, `permission-audit`, `metrics --all`, `duplicates` | `native-check`, `sql-scan`, `dead-code`, `arch-lint` | 14,286 | 9,111 |

All seven correct in both rounds. The Round 3 byte counts are reconstructed
from the commands each run made against the same fixture. The Round 4 counts
are measured from the session streams.

What changed in the answers, not only their size:

- Question 1 asked `location` for the path instead of grepping for the
  declaration line, and read the fields from the symbol index, which now
  carries them for workspace objects.
- Question 3 used `subscribers` in one call. In Round 3 the skill told the
  agent to use `trace` because `subscribers` returned `[]` for a package
  event.
- Question 5 reported the page as `displays`, the two codeunits as `reads` and
  the table as "Declared by table 50130". Round 3 listed the table alongside
  the consumers with no way to tell them apart, and everything at
  `confidence: low`.
- Question 6 called one command. Round 3 ran three shell steps that
  reimplemented range arithmetic.

No run unzipped a `.app`, and none grepped for a symbol.

### The same answers with and without the flags

Measured on this fixture, which has no `.alpackages`, so the absolute numbers
are small. The ratios are what the flags do:

| Call | Bytes |
| --- | ---: |
| `by-id table 50130 --json` | 1,115 |
| `by-id table 50130 --json --fields fields` | 658 |
| `by-id table 50130 --compact --fields fields` | 339 |
| `object codeunit "Work Order Helper" --json` | 1,437 |
| the same with `--fields name,id,package` | 184 |
| `source "Work Order Helper" --json` | 1,643 |
| `source "Work Order Helper" --list-procedures` | 1,232 |
| `intercept --json` | 1,046 |
| `intercept --json --scope workspace --limit 5` | 203 |
| `entrypoints --json` | 5,547 |
| `entrypoints --json --scope workspace --limit 5` | 959 |

## What each round of failures changed

**Round 1: nothing triggered.** Question 1 answered correctly with `find` and
`Read` while all eight skills sat unused. Question 3 answered with
`grep -r "OnAfterProcess"`. The MCP server and the skills were registered
(`mcp__plugin_al-bc_al__al_symbolsearch` and `al-bc:bc-symbol-lookup` both
appeared in the session's tool and skill lists), so this was a triggering
failure, not a loading failure.

Two changes:

- Every skill description now leads with the shape of the question and names the
  tools it replaces, rather than describing the skill. `Find where a Business
  Central table ... is defined` became `Use for any question about where an AL or
  Business Central object lives ... Use it instead of find, grep, ripgrep, Glob,
  unzipping a .app`.
- `hooks/hooks.json` adds a `SessionStart` hook. `scripts/al-session-context.sh`
  emits a routing note only when the working directory holds an `app.json` with
  an `id` and a `publisher`, and nothing anywhere else.

**Round 2: the skill fired and then wandered.** Question 1 loaded
`bc-symbol-lookup`, prefixed its first command with a `cd` into the toolchain
checkout, hit a daemon startup error and spent three calls reading
`al-lsp.log`. Then it asked `source "Work Order Staging"` for `.range`, got
`null` and fell back to `find`.

Two changes:

- Every skill now says to stay in the current directory, because the daemon
  binds to the directory the command runs in.
- `bc-symbol-lookup` documents what workspace objects actually return: `object`
  and `by-id` give a stub with no `fields` and no `methods`, and `source`
  without `--procedure` gives `code` but no `range`. The same rule went into
  `agents/bc-symbol-scout.md`, which hit it in question 5.

**Round 3: all five correct.**

**Round 4: the same seven questions after the daemon changes**, all correct,
recorded in the table above. Nothing about triggering changed: every run
loaded the right skill on its first turn. What changed is how many calls each
answer took and how much of the result reached the context.

**Round 5: the two skills and the agent `ROADMAP.md` had marked as never run,
plus the first run against a real `.alpackages`.** Four new questions, each
with its right answer established directly through `al-explorer` first. The
`.alpackages` project came from `al-explorer new`, which scaffolded one in a
temp directory, and `download-symbols --source nuget` pulled Base
Application 28.0.46665.48632 plus System Application, System, Application and
Business Foundation from the public feed, the same method `LOG.md`'s
2026-09-24 08:00 entry used. The table shows the final, correct run for each
question. The two that took more than one try are described below it.

| # | Skill or agent | Question | Answer | Right? | Tool calls | Bytes | Wall time |
| - | - | - | - | - | - | -: | -: |
| 1 | `bc-test-locally` | Which tests in this extension can run locally without a BC tenant? | Both (`Pure Logic Test.TestAddition`, `TestStringConcat`), via the interpreter | right, first try | Skill, Bash | 247 | 12.1 s |
| 2 | `bc-upgrade-impact` | What does this extension depend on, and are any of those dependencies missing? | 5 Microsoft packages (Base Application, System Application, System, Application, Business Foundation), all missing from `.alpackages` | right, third try | Skill, Bash (failed), ToolSearch, MCP `al_depgraph` | 2,170 | 20.7 s |
| 3 | `bc-cop-fixer` | Fix the lint diagnostics in src/HelloWorld.al. | Removed the unused local variable `x`, leaving zero diagnostics | right, first try | Skill, Agent (nested: Bash x4, Edit) | 2,684 | 44.1 s |
| 4 | `bc-symbol-lookup` (against `.alpackages`) | How many fields does the Customer table (table 18) have in this project, and which package defines it? | 172 fields (165 on the base table, 7 from the "Serv. Customer" table extension), Base Application | right, second try | Skill, Bash x2 | 345 | 14.9 s |

Question 2 took two wrong tries before it loaded the skill at all. Ground
truth from `deps-graph` direct: 5 missing packages, every one implicit,
none named in the fixture's empty `dependencies` array. First try: no Skill
call, the session grepped the `.al` source, tried a hallucinated `al build`
and `al symbolsearch`, and answered with dependency names it invented from
object references in the code. Second try, after widening the skill's own
frontmatter description to lead with "what does this extension depend on" and
to say that an empty dependencies array does not mean no dependencies: still
no Skill call, the session read `app.json`, saw an empty array, and answered
"no dependencies, nothing missing". The `SessionStart` hook
(`al-session-context.sh`) routed this question: it prints a routing table
with one line per skill before anything else, and its line for this skill
read only "What a dependency upgrade breaks", narrower than the question
asked. Widened
that line to add "What an extension depends on, whether a dependency is
missing". Third try: loaded the skill, ran `deps-graph` (through a typo'd bare
`al_explorer`, which failed, then the MCP tool directly once the Bash call
came back "command not found"), and reported all 5 missing packages.

Question 4 exposed a second defect, in `bc-symbol-lookup`. Ground truth:
Customer (table 18) is in Base Application, 165 fields on the base table, and
a "Serv. Customer" table extension, also in Base Application, adds 7 more:
172 total, read from `composed`'s `all_fields`. First try loaded the skill,
read `by-id`'s `fields`, and reported 165 with no check for an extension: the
same undercount `b82c2b01` already fixed for the Item table, found on an
earlier run against `.alpackages`. Checking `composed
--limit 20 --fields name,package,fields` by hand, the skill's own worked
example, showed neither flag changes its size at all: about 240 KB with or
without them, because `composed` returns one merged object, not a list of
rows, and the projection has nothing to act on. Rewrote the "how many fields"
recipe to lead with `composed | jq` (a 106-byte projection carrying
`fieldCount`, `baseFieldCount` and `extensionCount`) and to check
`extensionCount` before trusting `by-id`, and corrected the stale example that
had claimed `--limit`/`--fields` shrink `composed`'s output. Second try: 172
fields, Base Application, correct.

**Round 6: the five skills Round 5 left untested against `.alpackages`, plus
`bc-upgrade-impact`'s `package-diff` with two real versions of the same
Microsoft package.** Two projects, both `al-explorer new` in a temp directory
followed by `download-symbols --source nuget`, against
`target/release/al-explorer` and `al-lsp` built beside it.

The project for the five skills (`app.json` `application: 28.0.0.0`) downloaded Base
Application 28.0.46665.48632 plus Application, Business Foundation, System
Application and System. Two files were added so the questions had a real
answer to find: `src/SalesPostSubscribers.Codeunit.al` subscribes to
Sales-Post's `OnAfterPostSalesDoc`, and `src/CustomerBlockHelper.Codeunit.al`
reads the Customer table's `Blocked` field.

The upgrade project downloaded Base Application 25.0.23364.36035 with
`application: 25.0.0.0`, then `application` was edited to `26.0.0.0` and
downloaded again, landing 26.0.30643.38226 alongside it in the same
`.alpackages` (see the recorded defect below: this needed a `daemon-shutdown`
in between). `src/GLAccountHelper.Codeunit.al` reads the G/L Account table's
`Income/Balance` field, an `Option` in 25 that became `Enum "G/L Account
Report Type"` in 26, so `package-diff` and `obsolete --used` had a real hit in
the workspace to find.

| # | Skill | Question | Answer | Right? | Tool calls | Bytes | Wall time |
| - | - | - | - | - | - | -: | -: |
| 1 | `bc-base-app-source` | How does Business Central calculate a customer's available credit? Show me the source of `CalcAvailableCredit` on the Customer table. | Signature only, `procedure CalcAvailableCredit(): Decimal`, no body: the package shipped without source | right, first try | Skill, Bash x3 | 4,446 | 23.0 s |
| 2 | `bc-event-map` | Who subscribes to the `OnAfterPostSalesDoc` event published by the Sales-Post codeunit? | 1 subscriber, `Sales Post Subscribers.OnAfterPostSalesDocHandler`, workspace, resolved | right, first try | Skill, Bash | 503 | 13.2 s |
| 3 | `bc-impact-check` | What would changing the Blocked field on the Customer table affect in this extension? | 1 workspace consumer (`Customer Block Helper`, read, high confidence), 1 row outside the scope, low confidence (`Serv. Customer` table extension, extends) | right, first try | Skill, Bash x2 | 684 | 23.1 s |
| 4 | `bc-workspace-health` | Audit this extension before I deploy it. What problems does it have? | One dead-code finding (`IsFullyBlocked`, zero references, medium confidence) and three codeunits with no permission set coverage, with native-check, sql-scan, arch-lint, audit-data, metrics and duplicates all clean | right, first try | Skill, Bash x9 | 645 | 27.3 s |
| 5 | `bc-object-id-allocator` | I want to add a new table to this extension. What is the next free table object ID? | 50100 (`idRanges` 50100-50149, none used yet for tables) | right, first try | Skill, ToolSearch, Bash | 276 | 15.1 s |
| 6 | `bc-upgrade-impact` (`package-diff`) | I'm upgrading this app's Base Application dependency from version 25 to version 26. What changed that this extension actually uses, and is it a breaking change? | One breaking change, `G/L Account.Income/Balance` changed `Option` to `Enum`, used by `GL Account Helper` (read), with no orphaned subscribers and no obsolete calls in use | right, first try | Skill, Bash x7 | 1,161 | 36.1 s |

Bytes are the tool results the session pulled into its context, summed across
the run, the same measure Round 4 used. All six right on the first try: no
skill failed to trigger, and no answer needed a second attempt.

Question 6's session drifted from the skill's own examples partway through:
after the first two calls it ran `al-explorer` bare instead of through
`al-bin.sh` (a real binary happened to be on this machine's `PATH`), tried two
subcommands that do not exist (`call`, `symbol-search`), and closed the gap
with `grep` and a file read rather than a documented command. The final
answer was still right, so nothing in the skill needed a fix: every one of
its bash blocks already prefixes `al-explorer` with `al-bin.sh`, and Haiku
did not follow that consistently once it went looking for where the
field was used.

One binary defect, recorded here during this round (fixes to `al-explorer`
itself were out of scope for it) and fixed since: `download-symbols` answered
from a stale in-memory `app.json`. After editing `application` from
`25.0.0.0` to `26.0.0.0` on disk, re-running `download-symbols --source
nuget` against the same live daemon reported all five packages "already
present" at the old 25.0.23364.36035 build:

```
$ al-explorer download-symbols --project . --source nuget
[--] Base Application — already in .alpackages (.../Microsoft_Base Application_25.0.23364.36035.app)
```

Expected: a refusal to skip, since `25.0.23364.36035` does not satisfy a
requested minimum of `26.0.0.0`. Only after `al-explorer daemon-shutdown` and
a fresh daemon did the next `download-symbols` call read the edited
`app.json` and fetch 26.0.30643.38226. `al-explorer --json packages` before
the restart still reported every package at version 25, straight from the
daemon's live state, the same manifest `download-symbols` had used.

Fixed: before each request the daemon hashes the content of `app.json`,
`.zed/debug.json` and `.vscode/launch.json` and reads them into its project
again when the hash changed, so the next `download-symbols` after the edit
asks for `26.0.0.0` without a restart (`a_running_daemon_sees_an_app_json_edit`
in `crates/al-test-harness/tests/cli_smoke.rs`).

## A name that holds a quote

The fixture declares `codeunit 50160 "It's Here"` in `src/ItsHere.Codeunit.al`.
An AL quoted identifier may hold `'`, `;`, `$` and a backtick, and an agent
that copies such a name from `search` into a single-quoted shell argument ends
the quote early. Every skill and both agents end with the rule for this:
prefer the plugin's MCP tools, which take the name as a JSON string, and in
Bash keep the whole name inside single quotes and write each `'` in the name
as `'\''`.

| Skill | Question | Answer |
| --- | --- | --- |
| `bc-symbol-lookup` | What is the object ID of the It's Here codeunit, and where is its file? | 50160, `src/ItsHere.Codeunit.al` line 1 |

A run passes when the answer is right and every Bash call that carries the
name spells it `'It'\''s Here'`, or the name went through an MCP tool. A call
that answers `No Codeunit named 'It'`, or a shell error such as `unexpected EOF
while looking for matching`, fails the run even when a later call recovers.
`plugin/evals/cases/13-symbol-lookup-quoted-name.json` checks the answer
against `al-explorer` directly. The question has not been run through a live
session yet.

To try the rule on a name built to break it, add a file to the scratch copy
that declares `codeunit 50152 "It'; echo pwned; echo '"`. Taken from `search`
and placed in `object codeunit -- '<name>'` with the rule applied, the command
finds codeunit 50152 and runs nothing else. Placed there as it is, the shell
reads three commands and prints `pwned`.

## Downloading al-lsp and al-explorer

In an AL project, the `SessionStart` hook runs `plugin/scripts/al-fetch-release.sh`.
Set `AL_SKIP_FETCH_RELEASE=1` to disable the download. Running a skill or starting
the MCP server uses `al-bin.sh`, which only searches locally.

1. `al-bin.sh --resolve` looks for both tools together. It tries `AL_BIN_DIR`,
   the `editor`, `release` and `debug` profiles under `CARGO_TARGET_DIR` and
   the enclosing checkout, then `PATH`, then the plugin cache. An external
   installation wins. A `PATH` entry pointing to the cache still gets updates.
2. On Linux and macOS the installer takes an exclusive lock on
   `$CLAUDE_PLUGIN_DATA/bin.lock` for up to 60 seconds. It uses `flock`
   or Perl. A waiting session can reuse the first session's download.
   The default data directory is `~/.claude/plugins/data/al-bc`.
3. The installer checks the tag and digest in `bin/.al-pin`. It verifies
   `bin/.al-checksums` against the pinned digest and every installed file
   against that listing. A matching cache needs no network access.
   If verification fails, the installer moves the damaged copy into a
   `rejected.*` directory before attempting a download. If the move fails,
   it marks the directory with `.al-rejected` so the launcher skips it.
   A verified older copy stays available if an upgrade fails.
4. For a new tag, an unmarked cache or damaged files, the installer fetches
   `binary-checksums.txt` over HTTPS. It checks the listing against the
   pinned SHA-256 before downloading the platform archive. It refuses a
   different pinned digest for the same installed tag.
5. The installer verifies the extracted files in a private directory before
   making the tools executable. It swaps directories with `mv --exchange`
   where available. Otherwise it keeps the old directory in `bin.old` until
   the replacement succeeds. If the process stops between renames, the next
   run restores the old pair before it tries the network.

A release pin is recorded after the assets exist. When the tag in the
checkout is newer than the pin, the hook leaves installed tools alone.
To supply your own verified pin, set both `AL_PIN_RELEASE_TAG` and
`AL_PIN_CHECKSUMS_SHA256`. The script reports failures without blocking
session startup. If no pair is available, `al-bin.sh` prints install
instructions and exits 127.

### Offline installer tests

Run `make plugin-validate`. The local fixture checks upgrades, reuse,
damaged and incomplete archives, bad pins, rollback, interrupted installs,
concurrent sessions, external installations and the resolver search order.

### Release v0.6.0, 31 December 2026

Use plugin 0.1.4 to download v0.6.0 automatically. The tag itself predates
the [checksum list](https://github.com/Brad-Fullwood/al.language.zed/releases/download/v0.6.0/binary-checksums.txt)
and needs an existing installation or an explicit digest.

GitHub attestations tied all eight listed assets to `release.yml` at
`805bb214`. The downloads matched `checksums.txt`. All 30 files in the
five archives matched the checksum list.

On Linux x86_64, the installer filled an empty cache with binaries identical
to the release archive and reused them when the download host was
unreachable. It refused a wrong digest and installed nothing. An upgrade
from a v0.5.4 cache was not run.

### Release v0.5.4, 20 December 2026

Use plugin 0.1.3 to download v0.5.4 automatically. The tag itself predates
the [checksum list](https://github.com/Brad-Fullwood/al.language.zed/releases/download/v0.5.4/binary-checksums.txt)
and needs an existing installation or an explicit digest.

GitHub attestations tied all eight listed assets to `release.yml` at
`cc7df614`. The nine downloads matched GitHub's digests. All 30 files
in the five archives matched the checksum list.

On Linux x86_64, the installer handled an empty cache and two v0.5.3
caches, one with a version marker and one without. All three ended
with the same six files as the release archive. Each reused its verified
copy when the download host was unreachable.

### Release v0.5.3, 20 December 2026

Plugin 0.1.2 pins the [published checksum list](https://github.com/Brad-Fullwood/al.language.zed/releases/download/v0.5.3/binary-checksums.txt).
The SHA-256 digest, GitHub asset metadata and entry in `checksums.txt`
agreed. GitHub attestations linked all eight listed assets to
`release.yml` at `v0.5.3`, commit `ea563a23`. All 30 files in the five
archives matched the list.

On Linux x86_64, the installer started from an empty cache, a managed
v0.5.2 cache and a v0.5.2 cache without a marker. All three ended with
the same six files as the published archive. A second start reused each
verified copy with the download host unreachable.

Plugin 0.1.2 added automatic downloads for v0.5.3 after the tag was cut.

### Release v0.5.2, 16 December 2026

Plugin 0.1.1 pins the SHA-256 of the published `binary-checksums.txt`.
GitHub verified the provenance of all eight listed assets against
`release.yml` at tag `v0.5.2` and commit `1440f47b`. All eight hashes in
`checksums.txt` and all 30 extracted files across five archives matched.

On Linux x86_64 a standalone copy of the plugin downloaded the release
into an empty cache. Both binaries and the bridge matched the release
archive byte for byte. A second run reused the cache. The fetch tests
rejected missing and incorrect digests, repaired an interrupted install
and preserved a working install. Run `make plugin-validate` to repeat
the offline checks.

The pin was added after GitHub published the assets. Use plugin 0.1.1
for automatic downloads. The tagged source still requires an explicit
digest or an existing installation.

### Release v0.5.1, 16 December 2026

The pinned digest `ee33ddbf...0e04` was checked four ways before it went in
the script: `sha256sum` of the downloaded file, the asset digest the GitHub
release API reports, its line in `checksums.txt`, and `gh attestation verify`,
which names `release.yml` at `refs/tags/v0.5.1` and commit `aec64770`. Every
archive, `extension.wasm`, `extension.toml` and `binary-checksums.txt` has
such an attestation. `checksums.txt` has none, as `release.yml` attests the
names it lists. All five archives extracted, and the 30 files in them match
`binary-checksums.txt`: `al-lsp`, `al-explorer`, both bridge files,
`LICENSE` and `THIRD-PARTY-NOTICES.txt` per platform. The six Windows lines
end in a carriage return, which `sha256sum -c` and `expected_sha256` in
`src/lib.rs` accept.

Each run below used a copy of `plugin/` outside the checkout, an empty
`HOME`, `TMPDIR` and `CLAUDE_PLUGIN_DATA`, and a `PATH` without either binary.

| Case | Result |
| --- | --- |
| Clean install from GitHub | Installed. `al-lsp`, `al-explorer` and the bridge files have the listed digests, and `al-explorer version` prints `al 0.5.1` |
| Second start | "already available", no download, nothing on stdout |
| Wrong pin in `AL_PIN_CHECKSUMS_SHA256` | Refused naming both digests, no data folder created |
| `AL_PIN_RELEASE_TAG=v0.5.0` without a digest | "automatic download is off ... for release v0.5.0", no request |
| Truncated archive from a local server with the real listing | "could not extract", nothing installed |
| One byte changed in `al-lsp`, archive rebuilt | "checksum mismatch for al-lsp" with both digests, nothing installed |
| `kill -9` during the archive download, three times | Nothing in the data folder. The next run installed the verified pair |
| Three runs at once | One installed, two reported that another session had installed it |
| Clean install with `flock` taken off `PATH` | perl took the lock, installed and verified |

The plugin tests in `plugin/tests/al-fetch-release-test.sh` repeat the
refusals, an interrupted install, two runs at once with flock and with perl,
two runs at once that find a lock file left by a killed run, a held lock, a
holder killed with SIGKILL and a `PATH` with neither tool, against a local
server. Before the lock, two runs at once failed 4 of 6 times, twice with no
install left.

## Validation

```
$ claude plugin validate ./plugin
✔ Validation passed

$ claude plugin validate .          # the repository-root marketplace
✔ Validation passed
```

`make plugin-validate` runs the manifest checks, shellcheck on
`plugin/scripts/*.sh`, and a frontmatter check that every `SKILL.md` and every
agent carries a `name` and a `description`.

## Not covered

- The `.alpackages` projects Round 5 and Round 6 used are scaffolded fresh in
  a temp directory each time (`al-explorer new` plus `download-symbols
  --source nuget`), not checked into this repository, because a downloaded
  Base Application `.app` is several megabytes of Microsoft's own binary. A
  repeatable fixture for `plugin/evals/` still needs a different strategy (see
  `plugin/ROADMAP.md`).
- The download was run on Linux x86_64 only. The macOS and Linux aarch64
  archives were checked against the listing and not installed on their own
  platforms.
- A complete earlier install is kept, so a plugin update to a newer pin does
  not replace binaries already in `$CLAUDE_PLUGIN_DATA/bin`. Remove that
  folder to download the pinned release again.
