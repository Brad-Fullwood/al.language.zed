# editor-e2e — headless GUI end-to-end harness

Drives the AL **Zed extension** inside a real, headless Zed GUI — and compares
it side-by-side against **VS Code + Microsoft's official AL extension**
(`ms-dynamics-smb.al`) — inside an isolated Podman container. Nothing runs on
the host Wayland session, so it is safe on a developer's live desktop and in CI.

This is the GUI counterpart to the native smoke tests (the crate's
`cli_smoke` / `mcp_stdio` / `tui_smoke` integration tests, run with
`cargo test -p al-test-harness`, which drive the `al-explorer`/`al-lsp`
CLI/LSP/MCP/TUI surfaces); use this one to verify a change actually works in the
editor, not just in unit tests.

## Why a container

Zed and VS Code are GPU GUI apps. The container gives them their own headless
wlroots compositor (`cage`), software rendering (Mesa **lavapipe** for Zed,
Electron's bundled **SwiftShader** for VS Code), `grim` for screenshots, and
keyboard input for Zed (`wtype`). VS Code is driven through a small extension. The host session is never touched, because driving the host's Zed (shared process) and a
stray `pkill` can take down the developer's real editor windows.

## Prerequisites

- **podman** (rootless is fine).
- The `tree-sitter` CLI and Rust's `wasm32-wasip2` target. Unless you select
  `--prebuilt`, `drive.sh` builds the extension and grammar under
  `CARGO_TARGET_DIR` (default `target`). A dev extension linked to the
  checkout keeps its existing WASM files.
- `target/debug/al-lsp`. Cargo checks freshness on each Zed run unless
  `--prebuilt` or `--bin-dir DIR` selects an existing server. The
  host-built Linux binary runs as-is inside the Ubuntu container. `container/run-zed.sh`
  copies it, with `al-explorer`, the bridge and a `BUILD` stamp, into the container Zed's
  extension work dir (`dev/`), the place `make install` writes on a host. The extension does not
  look at `PATH`. The Zed assertion checks that the running server is that copy.

## Microsoft compiler and Base Application in Zed

Use local read-only mounts. Nothing from the toolchain or the symbol directory
is added to the image or the repository. The project and its packages are
copied into the disposable container. Use a dedicated folder with only the
five matching Microsoft packages for System, System Application, Business
Foundation, Base Application and Application.

1. Set `DOTNET_ROOT` to a portable Linux x64 runtime directory with `dotnet`
   and `host/fxr`. The verified runtime is Microsoft's .NET 10.0.14 tarball.
   A distribution build can require newer glibc than the Ubuntu image.
2. Set `AL_TOOL_PATH` to the directory containing `alc.dll` from Microsoft's
   `Microsoft.Dynamics.BusinessCentral.Development.Tools` package. The verified
   version is 18.0.43.1464, under `tools/net10.0/any`.
3. Set `AL_PACKAGE_CACHE_PATH` to the symbol folder. The fixture targets BC 28
   or later. The verified run used BC 29.1 packages.
4. For `--prebuilt`, prepare `gen-zed-index` under `target/debug` and a
   semantic build of `al-lsp` with `bridge/` and `al-explorer` beside it.
   Use `--bin-dir DIR` to select a staged release instead of `target/debug`.
   Use `--extension-wasm PATH` to select a separately built component.
   The default prebuilt files are `extension.wasm` and `grammars/al.wasm`.

From the repository root, run the following with those variables exported.
Omit `--prebuilt` for the normal rebuild. The driver checks the hashes of
the server, component and grammar copied into Zed against the host inputs.

```sh
d=crates/al-test-harness/editor-e2e
export AL_ZED_IMAGE=localhost/al-zed:toolchain
podman build --target zed -t "$AL_ZED_IMAGE" -f "$d/container/Containerfile" "$d/container"
"$d/drive.sh" --prebuilt --toolchain --symbols "$AL_PACKAGE_CACHE_PATH" \
  --proj-dir "$d/toolchain" --file src/CustomerProbe.Codeunit.al \
  --keys-file "$d/toolchain-keys.sh" --no-settings-prompt \
  --out target/toolchain/zed.png
```

To exercise actual typing, completion acceptance and saving, use the same
environment with the argument fixture.

```sh
"$d/drive.sh" --prebuilt --toolchain --symbols "$AL_PACKAGE_CACHE_PATH" \
  --proj-dir "$d/arguments" --file src/Delivery.Codeunit.al \
  --keys-file "$d/argument-keys.sh" --no-settings-prompt \
  --out target/arguments/zed.png
```

Zed selects an existing value or method, types a prefix, accepts the first
suggestion and saves. Each of 34 edits must match the entire expected file.
The first two complete `this.Del` in assignments. The globals and locals
have the same names but opposite types, so qualifying a name changes which
suggestion Zed should insert.
In `ReviewPosting`, `this.IsDelayed` is a method result even without
parentheses. Only the overload taking it by value can accept it. The next
edit replaces the method and must add one argument list.
Four edits replace the first argument of `Schedule`. The expression after
the comma selects either `DeliveryDate` or `DeliveryAllowed` for the same
`Del` prefix. These cover date arithmetic, a call on `this` and `StrLen`.
The same `Del` prefix tests repeated Text, Boolean and Integer arguments.
The option edits cover a field from the Item table, a value after `::`
and a local variable. The enum value `"begin"` must keep both quotes.
Typing `Hea` tests array and dictionary arguments, including replacements
before a comma. The test also completes a method after `Split(Parts).Get(1)`.
Eight edits accept calls with the same starting letters. Zed checks the
return type, quoting and whether an argument list already follows the name.
The last four replace a callee before an existing Text or Boolean argument,
including a nested method call and a comment. Only methods that accept the
remaining argument should appear.
The original and final projects must both compile. When the toolchain includes
CodeCop, the saved project must also be free of AA0008. The output contains the menu
screenshots, saved source, compiler output and `artifact-accept.log`.

For the eight field edits, run the same command with
`--proj-dir "$d/field-arguments" --file src/RouteHeader.Table.al` and
`--out target/field-arguments/zed.png`. Zed first replaces a field hidden
by a local variable, then completes the next argument on that saved line.
The remaining edits cover a reserved word, the local and record option
lists, a choice whose ordinal skips a blank entry, and fields on both
an array element and a record returned by a local procedure.

To check project diagnostics during an unsaved edit, run the pricing fixture.

```sh
"$d/drive.sh" --prebuilt --toolchain --symbols "$AL_PACKAGE_CACHE_PATH" \
  --proj-dir "$d/diagnostics" --file src/Pricing.Codeunit.al \
  --zed-settings "$d/diagnostics/settings.json" --no-settings-prompt \
  --keys-file "$d/diagnostic-keys.sh" --out target/diagnostics/zed.png
```

The project starts clean. Zed types `Draft` after `GetAmount` in the
declaration. Both unopened callers must appear in the Problems panel with
AL0132. Undo must clear both errors. The test compares the file on disk
with the original at each step and saves the three panel screenshots,
their OCR text and the analysis timings in `artifact-events.txt`.
The fixture disables autosave and optional analyzers so the only expected
findings are the two compiler errors.

The toolchain fixture deliberately calls a missing method. Its check requires the
compiler to report AL0132 at line 8, column 24, the semantic bridge to finish,
and Zed to display both the analyzer error and the Base Application hover for
table 18. It fails if a package did not load. Inspect `shot-customer.png`,
`shot-diagnostics.png`, `artifact-compiler.txt` and `artifact-toolchain.log`
beside the final frame. The OCR checks assume the English UI and default
theme. The generic `--toolchain` switch also supports other projects. It keeps
the compiler output for invalid source so the editor can still show the errors.

On 16 December 2026 the v0.5.1 extension WASM, Linux binaries and bridge
matched the published checksums. In the isolated Zed image the server reported
`aec64770af10`, five packages and 11,468 symbols. Hover showed Customer as
table 18 with 165 fields in Base Application. The direct compiler and Zed's
analyzer both reported AL0132 on `MissingEditorMethod`. The image used
Ubuntu 24.04 base and security repositories while the updates mirror had an
index mismatch. The normal image build keeps Ubuntu's default sources.

## Usage

```bash
# From anywhere in the repo:
crates/al-test-harness/editor-e2e/drive.sh                 # AL extension in Zed
crates/al-test-harness/editor-e2e/drive.sh --vscode        # same file in VS Code
crates/al-test-harness/editor-e2e/drive.sh --compare       # Zed | VS Code side-by-side
crates/al-test-harness/editor-e2e/drive.sh --file src/Table50100.al
crates/al-test-harness/editor-e2e/drive.sh --out /tmp/shot.png
crates/al-test-harness/editor-e2e/drive.sh --build-image   # force-rebuild the image
crates/al-test-harness/editor-e2e/drive.sh --zed-settings my.json  # theme and LSP settings for Zed
crates/al-test-harness/editor-e2e/drive.sh --no-settings-prompt  # pre-create al-lsp's .settings-prompt-shown sentinel
crates/al-test-harness/editor-e2e/drive.sh --source-index DIR  # copy a primed source-index store into the container
crates/al-test-harness/editor-e2e/drive.sh --symbols DIR   # .app symbol packages for the project in both editors
crates/al-test-harness/editor-e2e/drive.sh --line TEXT     # a line of the file that must be readable in the picture
crates/al-test-harness/editor-e2e/drive.sh --env BC_ACCESS_TOKEN  # pass a host variable to the editor, repeatable
crates/al-test-harness/editor-e2e/gallery.sh --symbols DIR # one comparison per AL object kind
```

Screenshots default to `target/` (`zed-extension-screenshot.png`,
`vscode-screenshot.png`, `al-editor-compare.png`). The first run builds the
image (downloads Zed + VS Code + the AL extension — several minutes); later
runs reuse it.

A run gives two verdicts and exits 0 when both are `PASS`:

- `PICTURE`: the container ended with exit code 0 and wrote a new picture for each editor. Pictures
  of an earlier run are deleted first.
- `BEHAVIOUR`: what the picture proves.
  - Zed: exactly one `al-lsp` runs inside Zed, from the `dev/` copy in the work dir. This shows that
    the extension activated, resolved the managed binary and recognized the file as AL.
  - Each editor: the active tab is the requested file, and a line of it is readable in the picture
    (OCR with tesseract). `--line` names the line. Without it the script picks lines from the file.
    This check is skipped when `--keys` is used, because the keys may open something else.
  - `--compare`: both editors have the same symbol packages and report them as loaded.

The fixture project has no symbol packages, so `--compare` and `gallery.sh` need `--symbols DIR` with
the `.app` files of Application, System and their dependencies, for example the `.alpackages` folder
of a project with the same `application` version. Without them the run fails `BEHAVIOUR` and names
the missing packages.

A failed run prints `RESULT: FAIL` and keeps its frames as `NAME.failed.png`, `zed.failed.png` and
`vscode.failed.png`, and its log as `NAME.failed.log`, in the output folder.

The text check needs tesseract in the image. Run `drive.sh --build-image` once when the image is
older than that.

## Developer journey

`journey.sh` replays a project from scaffold to publish with the built `al-explorer` and `al-lsp`:
scaffold, symbols, Zed, builds compared with Microsoft's compiler, tests, translations, publish, debug
and every documented command. Stages 2, 8 and 9 connect to the demo tenant.

```bash
crates/al-test-harness/editor-e2e/journey.sh                        # all stages
crates/al-test-harness/editor-e2e/journey.sh --offline --stages 1,5,6,7,10
JOURNEY_SYMBOLS=~/symbols crates/al-test-harness/editor-e2e/journey.sh --offline  # packages from a folder
```

It finds the compiler the way `al-explorer` does and writes into folders it made:

| Variable | Default | Use |
|---|---|---|
| `JOURNEY_ALC` | the `alc` of `al-explorer doctor` (`AL_TOOL_PATH`, then the dotnet tool) | Microsoft compiler to compare with |
| `JOURNEY_SYMBOLS` | none | Folder of symbol packages for stage 2 with `--offline` |
| `BC_ACCESS_TOKEN` | none | Token for the demo tenant |
| `JOURNEY_TOKEN_COMMAND` | none | Shell command that prints that token for `$JOURNEY_TENANT` |
| `JOURNEY_DATA_HOME` | `$XDG_CACHE_HOME/al-journey` or `~/.cache/al-journey` | Parent of the source index cache for stages 3 and 4 |
| `JOURNEY_LOG` | `journey.log` in the output folder | Progress log |
| `JOURNEY_TARGET_DIR` | `CARGO_TARGET_DIR`, then `target/` | Cargo output folder, as `--target-dir` |
| `DOTNET_ROOT`, `AL_TOOL_PATH` | none | A portable .NET runtime and the folder of `alc.dll`. With both and symbol packages in the project, stage 3 runs Zed with `drive.sh --toolchain --symbols` |
| `JOURNEY_PREBUILT` | `0` | `1` passes `--prebuilt` to `drive.sh`, so Zed loads `extension.wasm` and `grammars/al.wasm` as they are |

The run clears its output folder (`--out`) and one folder under `JOURNEY_DATA_HOME`, named after the user
and the checkout. Both hold a file `.al-journey` that says who made them. A folder without that file, with
another user's or checkout's, or behind a link is refused and left as it is. An empty `--out` folder is
accepted.

`SUMMARY.md` counts each result:

| Status | Meaning |
|---|---|
| `PASS` | The output or the file was checked and holds what it must |
| `ANSWERED` | The command ended as documented, nothing checked what it printed |
| `REFUSED` | The command said no, as documented |
| `FAIL` | Anything else |
| `NIGGLE` | It worked and something is worth a look, such as a slow step |
| `SKIP` | Not run on purpose: offline, or an earlier stage did not run |
| `ABSENT` | Not run, this machine lacks a prerequisite. The `00.prereq` rows name it |
| `SHOT` | A screenshot to judge by eye |

Exit code 1 means a `FAIL` row, 3 means no failure and at least one `ABSENT` row. The type and error
catalogue rows need the semantic bridge (the default build has it) and the compiler, and check known
content: the methods of `RecordRefClass` and the text of `AL0132`.

`journey/checklist-runs.tsv` is generated: `journey/gen-checklist-runs.py CHECKLIST.md`.

`tests/editor_e2e_scripts.rs` runs these scripts with stub programs and an empty home folder.

## Files

| File | Runs | Purpose |
|---|---|---|
| `drive.sh` | host | Entry point. Builds prerequisites, runs the container, collects + asserts. `--compare` stitches Zed vs VS Code. |
| `gallery.sh` | host | Loops `drive.sh --compare` over one file per AL object kind → `target/al-comparison/REPORT.md` + per-kind PNGs. |
| `journey.sh`, `journey/` | host | Developer journey, see above. |
| `differentiators.sh` | host | Captures Zed-only `al-explorer` capabilities (analysis/insight/metrics) → `target/al-comparison/ZED-DIFFERENTIATORS.md`. |
| `container/Containerfile` | build | Ubuntu + cage + Mesa + Zed + VS Code + `ms-dynamics-smb.al`. |
| `container/run-zed.sh` | in-container | Installs the prebuilt extension, launches Zed, trusts the project (so the LSP activates), screenshots. |
| `container/run-vscode.sh` | in-container | Launches VS Code (XWayland) with the probe extension, waits until the AL file is in front and checked, screenshots. |
| `container/vscode-probe/` | in-container | VS Code extension that opens the AL file as the only tab and reports the active tab and the symbol state. |
| `container/frame.sh` | in-container | Functions both editor runners share: project copy, screenshot and its text, state file. |
| `container/compare.sh` | in-container | Runs both, stitches a labelled side-by-side with ImageMagick. |
| `../src/bin/gen-zed-index.rs` | host (Rust) | Generates Zed's `extensions/index.json` from `extension.toml` so the prebuilt extension registers without a dev-compile. Run on the host by `drive.sh` and mounted in — the container ships no Python. |

## Gotchas (battle scars)

- **A window on a non-active Hyprland/wlroots workspace is not composited** —
  `grim` then captures whatever *is* visible at those coordinates, not your
  window. The container sidesteps this entirely (single fullscreen output), but
  it is why the host could never be screenshotted reliably.
- **Zed is gated by "Restricted Mode"** on untrusted projects, which *disables
  language servers*. `run-zed.sh` presses Enter ("Trust and Continue") and
  retries until `al-lsp` actually spawns.
- **Zed refuses software GPUs** unless `ZED_ALLOW_EMULATED_GPU=1` (set in the
  image); `ZED_HEADLESS=1` is the opposite of what you want — it forces non-GUI
  mode.
- **Electron ignores the wlroots virtual keyboard** — `wtype` reaches Zed but
  not VS Code. `vscode-probe` therefore opens the file through the extension API.
- **A tab can be active while a dialog covers it.** VS Code's welcome and sign-in
  dialog did this (`--skip-welcome` turns it off), so the picture itself is read too.
- **rootless podman uid mapping**: run with `--userns=keep-id` so the container
  user can write the mounted output dir and screenshots stay owned by you.
- The lavapipe ICD on Ubuntu 24.04 is `lvp_icd.json` (no `.x86_64` suffix).
