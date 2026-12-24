# Symbol & Package Engine

**Module:** `crates/al-symbols/src/`. **Status:** ✅ shipped

The symbol engine is why this project can answer advanced AL questions (search, completion, object
lookup, event discovery, impact) as ordinary in-memory queries instead of repeatedly invoking the
compiler or crawling packages. It reads Business Central `.app` packages natively, parses their
`SymbolReference.json` and manifest, caches the parsed result on disk, and indexes everything into
concurrent in-memory maps.

## Overview

| Capability | File | Summary |
| --- | --- | --- |
| Symbol index | `index/` | Concurrent (DashMap) multi-package index with secondary indexes |
| Symbol model | `model.rs` | `ObjectKind` (20+ kinds) + `SymbolEntry`. `SymbolReference.json` parsing |
| Disk cache | `cache.rs` | mtime/size/schema-validated binary cache of parsed packages |
| `.app` reader | `app_reader.rs` | NAVX header + ZIP → manifest + `SymbolReference.json` → entries |
| `.app` inspector | `app_inspect.rs` | enumerate/classify archive entries (source vs compiled) |
| Manifest | `manifest.rs` | parse `NavxManifest.xml` (Id/Name/Publisher/Version) |
| Composition | `composition.rs` | merge base object + extensions into a composed view |
| Events | `events.rs` | discover publishers/subscribers across the index |
| Source index | `source_index.rs` | map (kind,id,name) → embedded `.al` path for navigation |
| Virtual files | `virtual_file.rs` | extract embedded source or render an outline for go-to-def |
| NuGet | `nuget.rs` | resolve AL deps → NuGet package IDs. Download `.nupkg`. Extract `.app` |
| BC server | `bc_server.rs` | download `.app` from the BC dev endpoint |
| OAuth | `oauth/` | Microsoft Entra auth-code (PKCE) + device-code flows |
| Source availability | `source_availability.rs` | classify each object as workspace source, embedded source, generated outline or metadata only |

## How it works

### The index (`index/`)

`SymbolIndex` stores shared `Arc<SymbolEntry>` and maintains parallel DashMap secondary indexes:
by lowercase name, by kind+id, by kind, by extension target (`extends`), and a composed-object cache.
Common queries become direct map lookups. Package ZIP/JSON parsing runs in parallel, while the much
shorter index commit is applied in input order. Reloading a package therefore replaces its previous
generation deterministically instead of racing duplicate entries into secondary indexes.
Loading has no shared memory budget. The loader pool has half the cores, at least 2 and at most 4
threads by default (`al.indexThreads` overrides it, up to 64). Each thread can hold one package
payload of up to 200 MiB (`MAX_APP_FILE_SIZE`), and `load_packages_cached_lenient` keeps every
loaded package until it applies them. Peak memory is about the thread count times the largest
payload, plus the loaded packages. Package
generations are keyed by a canonical identity (the manifest's app GUID, with the folded display
name as fallback), so two vendors' apps that merely share a display name keep independent symbol
generations and never evict each other on (re)load. Name-based path lookups over an ambiguous
display name resolve deterministically. Search is
stable and relevance-ranked (exact name, prefix, then substring), with synthetic pseudo-types kept
out of user-facing results. A lazily-built ordered name catalogue lets bounded searches stop as soon
as the requested deterministic window is full, without taxing package load. On package
removal, all secondary indexes are pruned in lockstep, source/path
caches are removed, and affected composed views are invalidated, so a hot reload cannot serve stale
or dangling data. Synthetic pseudo-enums (generated for Option-typed fields, id = -1) are excluded
from id-based lookups, search, and default completion.

### Reading `.app` (`app_reader.rs`, `manifest.rs`, `app_inspect.rs`)

A `.app` is a NAVX header followed by a ZIP. The reader validates the `NAVX` magic and reads ZIP
entries directly from the package file, avoiding a duplicate whole-package allocation. Byte-buffer
callers use a standard-offset fast path plus a bounded fallback that verifies candidate ZIPs. It
decompresses `NavxManifest.xml` and `SymbolReference.json` (stripping UTF-8 BOMs, which BC emits
inconsistently, and tolerating
trailing NUL/EOF padding). Nested namespaces are flattened into a flat `Vec<SymbolEntry>`.
`app_inspect` separately enumerates every archive entry and classifies it (AL source / JSON / XML /
.NET assembly / other) by name and magic bytes, so you can tell a source-bearing package from a
symbol-only one. The read and extraction paths reject oversized packages/entries and excessive entry
counts. Full extraction is capped at 1 GiB, uses atomic per-file publication, and rejects traversal
through either archive paths or pre-existing destination symlinks.

### Caching (`cache.rs`)

Parsed packages are cached under the user cache dir as `[len][header JSON][objects JSON]`, keyed by
filename + FNV-1a path hash. The cache is validated against the `.app`'s mtime (sub-second precision)
and size, plus a `CACHE_SCHEMA_VERSION`. Any mismatch silently re-parses. Writes are atomic (temp +
rename), the cache directory is locked to 0700, and orphaned temp files from crashed writers are
cleaned up. Warm starts therefore skip re-reading and re-parsing large `SymbolReference.json`
payloads (the Base Application alone is ~6 MB). A bounded, best-effort garbage collection runs once
per process: cache files not rewritten for 30 days are deleted (orphans from removed/renamed package paths
included, and a cache hit reads a file without rewriting it) and the directory is capped at 4 GiB, oldest entries first. The virtual-source cache
(`~/.cache/al-lsp/symbols`) gets the same once-per-process sweep, since its hash-keyed files are
re-minted on every package update.

### Composition (`composition.rs`)

`get_composed(kind, name)` returns a `ComposedObject` merging a base object with every applicable
extension: fields (sorted by id, deduped), methods, controls, and enum values (sorted by ordinal).
It is cycle-safe by construction because it only walks base → extensions, never extension →
extension, and is cached with per-name invalidation. Field conflicts are rejected by either ID or name.
Enum conflicts by either ordinal or name. Concurrent cache misses converge on one shared result.

### Source navigation (`source_index.rs`, `virtual_file.rs`)

For go-to-definition into a dependency, `source_index` reads ZIP metadata directly from the `.app`
without buffering or memory-mapping the whole package, and scans bounded `.al` headers
to map (kind, id) / (kind, name) → internal ZIP path (with double-checked per-path locking and
mtime+size staleness). `virtual_file` then either extracts the embedded `.al` source or, when the
package ships no source, **renders an outline** (fields, methods, keys, enum values, properties) as a
read-only virtual file and locates the member's range so the editor can jump to it. Cache files are
regenerated when either the `.app` or the `al-lsp` binary is newer, and temp+rename
publication ensures a simultaneous navigation request never sees a partially-written file. Source
archive indexing is canonical-path deduped and bounded by package size, entry count, and a 32 MiB
per-source extraction limit.

### Symbol acquisition (`nuget.rs`, `bc_server.rs`, `oauth/`)

Two download backends:

- **NuGet (`nuget.rs`):** resolves `app.json` dependencies to NuGet v3 package IDs (including the
  inconsistent Microsoft IDs found by observation, such as `Microsoft.Application.symbols` and
  `Microsoft.BaseApplication.symbols.{GUID}`, and country-specific variants), caches the service
  index, downloads `.nupkg`s concurrently behind a four-request semaphore, dedupes concurrent requests
  for the same package, retries transient feed failures, and streams through a 200 MiB cap rather than
  buffering a whole package in RAM. Version resolution is numeric and deterministic. A requested
  release line never silently falls forward to an unrelated major/minor. The inner `.app` is
  size-capped, identity/version-validated against the requested dependency, and atomically published.
  Built-in feeds, in order: `MSAppsV2` (versions 26 on) and `MSApps` (17 on), which hold Microsoft's
  apps with their AL source under IDs without `.symbols`, then `MSSymbolsV2` and `AppSourceSymbols`
  (the two Microsoft's client uses, `NuGetPackageDownloader.cs:47,49`), then the older `MSSymbols`.
  The first feed that serves the package wins, so an exact build that only a later feed has can be
  replaced by a newer build of the same release. Other publishers are not asked for on the source
  feeds. Microsoft ships its large apps from version 26 as a ready to run package: an outer `.app`
  with `readytorunappmanifest.json`, the ordinary `.app` and compiled server files. Only the ordinary
  `.app` is kept.
  A package already in the project's package folder satisfies its dependency and is not requested
  again. The run then looks for Microsoft packages there without AL source and swaps each one for the
  same build from a source feed (`source_upgrade.rs`). The swap needs `SymbolReference.json` to have
  the same size and CRC in both, as a localized app shares its app ID and version with the worldwide
  one. The country for the request comes from the manifest's `Brief`, `Base Application (GB)`. A
  package without a match stays as it was, and the run says why.
  NuGet serves Microsoft and published AppSource apps. An app published only to a tenant is a 404
  there, and the run prints which dependencies need `--source server`. The two sources can resolve
  different builds of the same app (symbol-only package on NuGet, full package on the server).
- **BC server (`bc_server.rs`):** GETs `/dev/packages?publisher=…&appName=…&versionText=…` with auth,
  with four-request concurrency, same-package request dedupe, bounded retry/backoff for transient
  transport/429/502/503/504 failures, and a 200 MiB streaming cap. It verifies NAVX plus manifest
  identity/minimum-version before atomically publishing a file named `{publisher}_{name}_{version}.app` from the downloaded manifest
  (the requested version can differ from the one served, so the name shows the real version).
  A leftover file named after the requested version for the same app id is removed.
  It caches the access token in an `RwLock`. A 401/403 clears it and returns `AuthenticationFailed`
  without a retry.
- **OAuth (`oauth/`):** Microsoft Entra authorization-code flow with **PKCE** (browser → localhost
  redirect) and a **device-code** fallback for headless environments, with disk-cached refresh
  tokens, tenant/GUID validation, env-var overrides (`BC_CLIENT_ID`/`BC_ACCESS_TOKEN`),
  and **zeroized** token memory on drop. A cloud download never builds a URL without a tenant GUID
  and passes the tenant registry check, see [project trust](project-trust.md#tenant-registry-and---tenant).

**NuGet version choice.** With `--tenant`, `download-symbols --source nuget` asks the tenant for its
Base Application version (the call behind "The environment runs BaseApp ...") and requests the four
application packages at that version, falling back to its release line when the exact build is not on the
feed. `System` is requested by release line, since its build numbers differ. The command prints which
version it chose and why. Without `--tenant`, app.json decides, and the output says so. `al-explorer new
--tenant` writes app.json application and platform as the tenant's `major.0.0.0` when the lookup works.

Freshly downloaded symbols are loaded into the workspace **without a daemon restart**.

## Microsoft comparison

| Aspect | This project | Microsoft AL extension |
| --- | --- | --- |
| `.app` reading | native NAVX/ZIP reader, in-process | compiler/extension internal |
| Symbol model | in-memory multi-dimensional index | flat symbol lists downloaded by the extension |
| Caching | disk cache validated by mtime/size/schema. Warm starts skip re-parse | server-side compile of system apps |
| Composition | explicit composed-object view (base + extensions) | resolved internally by the compiler |
| Download | native NuGet **and** BC-server backends, concurrent, deduped, no restart | extension's download-symbols command |
| Auth | native Entra PKCE + device code, token fields zeroized on drop | extension/VS Code auth |
| Source-free/symbol-only packages | renders a public-API outline or identity-only target for navigation | navigates compiler symbols |

## Why this approach

Microsoft's symbol download gives you packages. This engine turns them into a queryable model once
and reuses it everywhere. The disk cache makes warm starts cheap, composition makes table/page
extension workflows correct, and the dual NuGet/BC-server download with no-restart loading means
dependency changes don't interrupt your session. Crucially, the same index powers completions, hover,
definitions, event discovery, and impact analysis, so all of those are fast for the same reason.

## How to use

- **CLI:** `al-explorer search <q> [--limit N]`, `object <type> <name>`, `by-id <type> <id>`,
  `source <name> [--kind <type>] [--package <name>] [--procedure <name>|--trigger <name>|--list-procedures]`,
  `location <name> [--kind <type>] [--package <name>]` (prints `path:line`, materialising a package
  object as a virtual file), `composed [<kind>] <name>`, `packages`, `deps`, `events <name>`,
  `subscribers <event>`.
- **Download:** `al-explorer download-symbols --source server|nuget`.
  `al-explorer authenticate`. `al-explorer clear-cache`.
- **LSP execute commands:** `al.downloadSymbols`, `al.downloadSymbolsServer`,
  `al.downloadSymbolsNuget`, `al.clearSymbolCache`.
- **MCP:** named aliases `al_downloadsymbols` and `al_symbolsearch`. All other shared symbol/package
  methods (`object`, `byId`, `composed`, `packages`, `deps`, events/subscribers, authentication, cache
  operations, and so on) are available through `al_call`.

## Symbol sources & `appLocalFolderPaths`

The index loads `.app` packages from three places:

- the configured `al.packageCachePath` (default `.alpackages/`).
- Packages downloaded on demand via the NuGet / BC-server backends above.
- Every configured `al.appLocalFolderPaths` directory.

The `al.appLocalFolderPaths` setting (the way the Microsoft AL extension points at extra local `.app`
folders) is applied during LSP, daemon/CLI/TUI, and core-workspace initialization. Relative paths are
resolved from the directory containing `app.json`. The package cache has first priority, followed by
local folders in configured order. Scans are deterministic, ignore non-files/non-`.app` entries, and
keep the newest parseable versioned filename across folders (exact filename ties keep the earlier
folder). LSP configuration changes replace the file-backed symbol generation in place, reload runtime
enums, and invalidate dependent analysis without a restart. If every file in a non-empty replacement
set is invalid, the last good generation is retained instead of blanking the index. The daemon
lists the folders again before a request when a package in them, or a setting that names them,
changed on disk (see [daemon protocol](daemon-protocol.md)), and loads the packages as workspace
initialization does. Workspace initialization loads packages leniently: a corrupt or truncated
`.app` (a common state after an interrupted download) is skipped with a per-package warning instead
of aborting initialization, and the failures are reported in the init result.

Dependency acquisition checks each loaded package's manifest GUID and minimum version. A single
cached package therefore cannot suppress downloads for unrelated missing dependencies, and a package
with the right filename but the wrong identity/version does not count as satisfied.

## Limitations

- `.app` symbols expose the **public API declaration, not call-site bodies**. A package entry carries
  an object's signatures, fields, keys, enum values and properties, but procedure *bodies* are
  compiled away. A symbol package does not carry them. Consequences:
  - When a package has no embedded source, navigation opens a **reconstructed outline** (see
    `virtual_file::render_outline`): valid AL with full signatures, and an empty `begin end;` wherever AL needs a body.
    Name-scoped kinds (interface, profile, controladdin, …) render without a numeric object ID, and
    any name that is not a plain identifier is quoted (embedded quotes doubled). That
    virtual file is now prefixed with an explicit header (`virtual_file::OUTLINE_NOTE`) stating it is
    the public API only, with bodies unavailable, so the reader is never misled into thinking an empty
    body means an empty method.
  - The `source` query (`al-explorer source` / daemon `source`) returns the same outline with a
    structured availability value and note. It reports `embedded_source` only after extraction
    succeeds. Otherwise it returns `generated_outline` or `metadata_only`. Same-name ambiguities are
    rejected until `--kind` and/or `--package` identifies one object.
  - Cross-package "who calls this" cannot be recovered from package symbols alone. The call graph
    reads it from workspace source and from the AL source a package embeds (the dependency source
    index). Affected-test selection treats declarations with neither as having no call sites.
