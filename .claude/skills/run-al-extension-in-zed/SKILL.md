---
name: run-al-extension-in-zed
description: Run, screenshot, and end-to-end test the AL Zed extension inside a REAL headless Zed GUI in an isolated Podman container (never touches the host desktop), and compare it side-by-side against VS Code + Microsoft's official AL extension. Use to screenshot the extension, verify a grammar/LSP/extension change in the actual editor, or produce a Zed-vs-VS-Code comparison.
---

# Run the AL extension inside a real (headless) Zed GUI

The extension only truly "works" when Zed loads its WASM, highlights an AL file
with the tree-sitter grammar, and spawns `al-lsp`. This skill drives exactly
that — a **real Zed GUI**, rendered headless inside an **isolated Podman
container** so it never touches the host Wayland session — and can compare it
against **VS Code + Microsoft's `ms-dynamics-smb.al`**.

The harness lives in the repo as a first-class, CI-invokable part of the
`al-test-harness` crate (not in this skill dir). Full docs:
`crates/al-test-harness/editor-e2e/README.md`. This skill is its quick path.

> ⚠️ Do **not** launch Zed/VS Code on the host to test the extension, and never
> `pkill` editor processes — Zed shares one process across windows, so that
> takes down the developer's real windows. Always use the container harness.

## Prerequisites (on the host)

- `podman` (rootless is fine).
- For Zed and `--compare` runs: the `tree-sitter` CLI and `rustup`. On each of
  these runs `drive.sh` rebuilds `extension.wasm` (target wasm32-wasip2) and
  `grammars/al.wasm` from the working tree, so the screenshot shows the current
  source. `--vscode` runs need neither.

`drive.sh` builds `al-lsp` only when `target/debug/al-lsp` is missing. After an
`al-lsp` change, rebuild it with `cargo build -p al-lsp --bin al-lsp` first, or
the container runs the old binary. The container image is built on first run
(it downloads Zed, VS Code and the AL extension, which takes several minutes once).

## Run (agent path)

```bash
# AL extension in real headless Zed -> target/zed-extension-screenshot.png
crates/al-test-harness/editor-e2e/drive.sh
```

Prints `PICTURE: PASS` (a new picture exists), `BEHAVIOUR: PASS` (one `al-lsp` runs
inside Zed, the requested file is the active tab and a line of it is readable) and
`PASS (zed), screenshot: ...`. A failed run exits 1 and keeps `*.failed.png` and `*.failed.log`.
Then look at the PNG — you should see AL syntax highlighting and the file tree.

```bash
# Same file in VS Code + Microsoft AL extension
crates/al-test-harness/editor-e2e/drive.sh --vscode

# Side-by-side comparison -> target/al-editor-compare.png
# DIR holds .app symbol packages (the fixture has none, and the run fails without them)
crates/al-test-harness/editor-e2e/drive.sh --compare --symbols DIR

# A different AL file from the bundled fixture project
crates/al-test-harness/editor-e2e/drive.sh --file src/Table50100.al

# Force-rebuild the container image (after editing the Containerfile, or when a run
# says that tesseract is missing)
crates/al-test-harness/editor-e2e/drive.sh --build-image
```

Always **open and inspect the screenshot**. The verdicts do not check the
highlighting or the layout.

## What this verifies vs. the native harness

- **This skill (GUI e2e):** the WASM extension loads in real Zed, the grammar
  highlights, the language is recognized as `AL`, and `al-lsp` is spawned by
  Zed — the full integration path a user experiences. Plus the VS Code
  reference comparison.
- **`/run-al-language-zed` (native):** the `al-lsp` LSP protocol, the
  `al-explorer` CLI/TUI, and the MCP server, driven directly against the
  fixture — faster, and the right tool for protocol/CLI-level changes.

Use the native harness for logic/protocol changes; use this one to confirm the
change is correct **in the editor**. See
`crates/al-test-harness/editor-e2e/README.md` for the Gotchas (Restricted Mode
trust, software-GPU flags, Electron input over XWayland, etc.).
