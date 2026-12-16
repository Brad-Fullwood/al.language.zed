# XLIFF & Translation

**Module:** `crates/al-analysis/src/xliff/`. **Status:** ✅ shipped

Business Central apps are translated via XLIFF 1.2 files. This toolchain extracts translatable text
from AL source, generates and refreshes XLIFF files, tracks translation state, and lists untranslated
entries natively, using `alc`'s hash-based translation-unit IDs so translation memories and
existing `.g.xlf`/language files stay compatible.

## What it does

- **Extraction** (`extract_translation_units`): finds the object declaration (skipping any length of
  licence banner, block comments, and `namespace`/`using` directives), then walks the file's brace
  nesting so each `Caption = '…'` / `ToolTip = '…'` is attributed to the member that actually
  contains it (a table field, a page control, or a page action), and object-level properties are
  attributed to the object. `Label '…'` declarations (single-quoted with `''` escaping) are keyed by
  the label's own name. Declarations marked `Locked = true` (or bare `Locked`) are excluded, matching
  Microsoft AL. An empty `Caption = '';` is emitted as an empty-source unit, as `alc` does.
- **Translation-unit ID format:** Microsoft's `GetLanguageSymbolId` scheme: each name component is
  an FNV-1 hash of the name's UTF-16LE bytes biased by `i32::MAX`:

  ```text
  Table 3625681466 - Property 2879900210
  Table 3625681466 - Field 1029036599 - Property 2879900210
  Page  2931038265 - Control 2718011747 - Property 1295455071
  Codeunit 1535166296 - NamedType 3010734695
  ```

  This is the same hash `crates/al-emit/src/assemble.rs` implements and verifies against `alc`, so
  `xlf refresh` against an `alc`- or Microsoft-produced file matches IDs instead of marking
  everything added/removed.

  **Extension objects.** The id root of an extension object follows alc's
  `GetFoldingExtensionObject`. A customization object is its own root. When the project declares the
  object an extension extends, that object is the root (`Table <hash of the target>`). Otherwise the
  extension with the lowest object id among the project's extensions of that target is the root, with
  its own kind and name. The extractor reads every object header in the project first, because one
  file does not hold enough to pick the root. Each unit of an extension also carries alc's
  `al-object-target` attribute: `<TargetKind> <hash of the target>` for properties, and the extension
  itself for labels. `xlf refresh` keeps the attribute.

  **Unit kinds.** Besides captions, tooltips and labels, the extractor writes the units alc writes for
  report columns, data items and labels, enum values, query columns and filters, page extension
  `modify` changes, `OptionCaption`, and the implicit caption of a table field without one.

  **Features.** `xlf generate` is an explicit request for the file, so it behaves as if `TranslationFile`
  were set, the feature that makes alc write the `.g.xlf`. `GenerateCaptions` (case-insensitive, from
  the app.json `features` array) adds the units alc synthesizes for objects, actions and option fields
  without a caption. `AllTranslationItems`, `GenerateLockedTranslations`, `LcgTranslationFile` and
  `TranslationsWithNamespaces` are not honoured: locked text stays out, there is no `.lcg` file, and
  the units have no namespace prefix. `xlf generate` orders the units by id, ignoring case, so a file
  alc wrote lists the same units in another order (see **Unit order** below). A target written with
  a namespace (`extends Foo.Bar`) is hashed as written and differs from alc.

  **Unit order.** alc 18.1 writes two XLIFF files, checked on a synthetic project with
  `TranslationFile` set:
  - `Translations/<app>.g.xlf`, on disk and inside the `.app` with the same bytes. Units are ordered
    by object type (Table, Codeunit, Page, Enum), then object name ignoring case, not object id.
    Within an object come its own properties, then its labels by name ignoring case, then its fields,
    controls or values in declaration order.
  - `TextData/<app>.TextData.en-US.xliff`, inside the `.app` only. Units are sorted by id and the file
    holds only table, field, page and control captions, without labels or enum value captions.

  The native `.app` build writes both files in the alc order, the `.g.xlf` when `TranslationFile`
  is set. `al-emit/tests/package_contents.rs` compares their bytes with an alc package.

  **Verified against alc 18.1.** `crates/al-analysis/tests/xliff_alc.rs` compares ids and
  `al-object-target` with the `.g.xlf` alc wrote for a synthetic project, for `TranslationFile` and
  for `TranslationFile` plus `GenerateCaptions`.
- **Generation** (`generate_xliff`): emits an XLIFF 1.2 document (source/target/state/note per unit).
  This is the `*.g.xlf` generated base, the source of truth from a build. The file is named
  `<app.json name>.g.xlf` with the spaces kept and the characters a file name cannot hold removed, as
  alc does. `original` is the app name, the group id is `body`, and every unit has a Developer note,
  empty when the text has no `Comment`. When `xlf refresh` finds both that file and an older
  `<name without spaces>.g.xlf` in `Translations`, it uses the one named for app.json.
- **Parsing** (`parse_xliff`): reads an existing language file (e.g. `de-DE.xlf`), preserving targets
  and states. A duplicate `trans-unit id` in the input keeps the *first* occurrence (document order)
  and logs a warning, so a malformed file cannot silently overwrite a reviewed translation.
  An XML reader reads any well-formed XLIFF 1.2 layout, including a whole unit on one line and
  character references such as `&#246;`. Malformed XML is refused with an error, and `xlf refresh`
  then writes nothing. A path that is not a regular file (a FIFO or a device) is refused before it
  is opened.
- **Refresh** (`refresh_language_file`): brings a language file up to date with the generated file by
  editing its text in place. See **Refreshing a language file** below.
- **Untranslated:** lists units with no target. Units marked as removed and units in state `final` are
  left out.
- **Suggest** (`suggest_translations`): indexes translated/final units already present in
  the language file, then tries an exact normalized-source match, a fuzzy token-overlap match, and
  finally workspace object/table-field names. Results include an origin (`tm-exact`, `tm-fuzzy`, or
  `name`) and confidence score. This is deterministic translation-memory reuse, not machine
  translation.
- **State model:** `new`, `translated`, `needs-review-translation` and `final` have a meaning here. Any
  other state, such as `needs-review-l10n` or `signed-off`, is read and written as it is.

Defensive bound: `MAX_XLF_FILE_BYTES = 64 MiB`.

## Refreshing a language file

If someone saves the language file during a merge, refresh compares the text again before
replacing it and returns `CONTENT_MODIFIED` on a difference. Run refresh again against the saved
file. On Unix the folder stays open during the merge and a moved folder also stops the write.
A save between that last comparison and the rename can still be lost.

The refresh changes the parts listed here. All other bytes of the file stay, including inline
elements in targets, unit attributes, translator notes, namespace declarations, unit order, line
endings, a byte order mark and the XML declaration. A file that needs no change is not written.

| Part | What the refresh does |
| --- | --- |
| Notes from `Developer` and `Xliff Generator` | Written from the generated file |
| `al-object-target`, and `maxwidth` with its `size-unit` | Written when the generated unit has them |
| Unit with a changed source | The new source is written, the target is kept with state `needs-review-translation`, and `approved="yes"` becomes `no`. An empty target keeps its state |
| New unit | Added after the unit it follows in the generated file, with an empty target in state `new` |
| Unit the generated file no longer has | Kept, and marked with `<note from="al-explorer xlf refresh">` |
| Missing `source-language`, `target-language` or `original` | Filled in from the generated file, and the culture from a name such as `App.fr-FR.xlf`. A value the file has is kept, also when the file name says something else |

**Removed units.** The note marks the removal, and `state`, `state-qualifier` and `approved` stay as
the translator left them. When the unit is generated again the refresh deletes the note, so a unit
that was `translated` is `translated` again and the file has its old bytes. A note is part of core
XLIFF 1.2, so other tools show it and keep it. Versions up to 0.5.0 wrote state `final` on removed
units. The earlier state is not in such a file, so a unit marked that way stays `final`.

**Counts.** The result is read back before it is written. A unit counts as `preserved` when its source
is unchanged and its target, attributes and notes are equal in the new text. A refresh that would
lose one of them, or that a second refresh would change again, writes nothing.

**Refused files.** The command exits with 1, names the file, the unit or line and one of these codes,
and leaves the language file as it was. Both files are checked first. `untranslated` and `suggest`
only read, and accept more.

| Code | Reason |
| --- | --- |
| `malformed-xml` | Not well-formed XML, an undeclared entity or an undeclared namespace prefix |
| `unsupported-encoding` | The declaration names an encoding other than UTF-8. A UTF-16 file is refused as well |
| `not-xliff`, `unsupported-version` | The root is not `<xliff version="1.2">` |
| `missing-file`, `multiple-files`, `missing-body`, `multiple-bodies` | The file does not have one `<file>` with one `<body>` |
| `missing-unit-id`, `duplicate-unit-id`, `misplaced-unit` | A unit without an id of its own, or outside the body |
| `missing-source`, `duplicate-source`, `duplicate-target` | A unit without one source, or with two targets. `<source/>` is an empty source and is accepted |
| `source-language-mismatch` | The two files have different source languages |
| `unknown-target-language` | Neither the header nor the file name gives a culture |
| `unreadable-source` | A source placeholder without `equiv-text` cannot be compared with the generated text |
| `segmented-source` | The source changed and the unit has a `<seg-source>` made from the old one |
| `unsupported-content` | The generated text has an element or attribute from another namespace |
| `not-preserved` | The check of the new text found a difference |

The new file has the permissions of the old one.

## Microsoft comparison

| Aspect | This project | Microsoft AL extension |
| --- | --- | --- |
| Generate `.g.xlf` | ✅ native | ✅ (via `alc`, `TranslationFile` feature) |
| Refresh/merge translations | ✅ native, edits the language file in place | partial (3rd-party tools commonly used) |
| List untranslated | ✅ | ❌ (3rd-party) |
| Suggest translations | ✅ translation-memory and symbol-name matching | ❌ |
| ID compatibility | ✅ same ids and `al-object-target` as `alc` for `TranslationFile` and `GenerateCaptions`. Targets written with a namespace get another id | reference |
| Other translation features | ❌ `AllTranslationItems`, `GenerateLockedTranslations`, `LcgTranslationFile` and `TranslationsWithNamespaces` are not honoured, and `xlf generate` orders units by id | ✅ |

The generated `.g.xlf` and the ID scheme are deliberately Microsoft-compatible, so these workflows
drop into an existing BC translation pipeline.

## Why this approach

Translation maintenance (re-generate, merge into each language, find what's still untranslated) is a
repetitive, scriptable chore that the official extension only partly addresses, pushing teams to
third-party tools. Doing it natively in the same engine, with Microsoft-compatible IDs, makes it
one CLI command (and CI-automatable) without leaving the toolchain.

## How to use

```
al-explorer xlf generate [--project <dir>]      # write the .g.xlf base (Zed: AL: XLIFF Generate)
al-explorer xlf refresh <lang.xlf> [--generated <base.g.xlf>]   # finds the .g.xlf when omitted
al-explorer xlf untranslated <lang.xlf>
al-explorer xlf suggest <lang.xlf>              # translation-memory and symbol suggestions
```

These are shared daemon workflows. The CLI exposes dedicated `xlf` subcommands. The language
package has an *AL: XLIFF Generate Translation File* task, and this repository's contributor
`.zed/tasks.json` adds refresh, untranslated and suggestion tasks. MCP can invoke every XLIFF method
through `al_call` (for example, `method: "xlf.refresh"`).

Every `.xlf` path these methods take must resolve inside the project the daemon serves, and
a file is read only when it is a regular file under the 64 MiB cap. The language file `refresh`
rewrites must end in `.xlf` and resolve under the project root, so a package folder outside the
project is not written. `generate` writes to the
project's own `Translations` directory, refuses one that resolves outside the project, and
replaces a symbolic link at the generated file's name rather than writing through it.

## Limitations

- `refresh` reads UTF-8 files with one `<file>` element.
- A `maxwidth` the generated file no longer has stays on the unit.
- `suggest` reuses translations already present in the supplied language file and workspace symbol
  names. It does not call a machine-translation service or an external translation-memory database.
- Suggestions are reported for review. This command does not rewrite the language file.
