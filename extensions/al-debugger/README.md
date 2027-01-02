# AL Debugger for Business Central

Use this companion if you already have AL editing support, for example
[AL (Business Central)](https://zed.dev/extensions/al-business-central).
It registers only the `al-debugger` adapter. If you use the [full local extension](../../README.md#installation),
keep using its `al` adapter. It already includes the debugger.

## Install the prebuilt companion

1. From the same [GitHub release](https://github.com/Brad-Fullwood/al.language.zed/releases),
   download `al-debugger.zip` and `checksums.txt`. Check the ZIP's SHA-256
   against the `al-debugger.zip` line. The loose `extension.wasm` and
   `extension.toml` belong to the full extension.
2. Quit Zed. Extract the ZIP into a new `al-debugger` directory under Zed's
   `extensions/installed` folder. On Linux this is normally
   `~/.local/share/zed/extensions/installed/al-debugger/`, on macOS
   `~/Library/Application Support/Zed/extensions/installed/al-debugger/`.
   Keep `extension.toml`, `extension.wasm` and `debug_adapter_schemas/` directly
   inside `al-debugger/`. Leave any existing dev-extension link untouched.
3. Restart Zed and follow [Replay a snapshot](#replay-a-snapshot). The ZIP
   contains the Zed component. First use still downloads the native tools.

## Install from source

1. Install [Rust with rustup](https://rustup.rs/) and keep a checkout of this
   repository that contains this directory. The companion shares Rust sources
   with the parent repository. It needs no grammar submodule.
2. In Zed, run **zed: install dev extension** and select **extensions/al-debugger**
   inside the checkout. Selecting the repository root installs the full extension.

## Replay a snapshot

1. Add the following entry to your project's `.zed/debug.json` array. Replace
   the example path with the absolute path to an existing AL snapshot archive.
2. Run **debugger: start** and select **Replay AL snapshot**. Replay needs no
   Business Central connection. A launch without `snapshotFileName` can publish
   an app, so keep that field for replay.

```json
[
  {
    "adapter": "al-debugger",
    "label": "Replay AL snapshot",
    "request": "launch",
    "snapshotFileName": "/path/to/trace.zip"
  }
]
```

For an existing native AL debug task, change only its adapter from `al` to
`al-debugger`. The [schema](debug_adapter_schemas/al-debugger.json) covers
launch, attach, snapshot capture and replay. Capture uses `"request": "attach"`,
`"snapshot": "capture"` and a supported `breakOnNext` client.

On first use the companion downloads the matching platform archive and binary
checksums from [GitHub Releases](https://github.com/Brad-Fullwood/al.language.zed/releases).
It runs the verified `al-lsp` executable in debugger mode (`--dap`) and reuses
its own cached release offline. It ignores the full extension's managed dev copy.
Optional compiler settings and the `al.useOfficialDap` override still come from
`lsp.al-lsp.settings`. No language server needs to be enabled.

## Package checks

The companion is not listed in the Zed gallery. Zed's [publishing prerequisites](https://zed.dev/docs/extensions/publishing/prerequisites)
require a distinct debugger and manual testing in Zed at the proposed commit.
The [registry packager](https://github.com/zed-industries/extensions/blob/main/src/package-extensions.js)
can select `extensions/al-debugger` within this repository. Keep its Cargo and
extension versions aligned with a published native release.

From the repository root, with dependencies cached and the `wasm32-wasip2` target installed:

```sh
python3 scripts/check-debugger-package.py
cargo test --offline --locked --manifest-path extensions/al-debugger/Cargo.toml --lib
cargo build --offline --locked --manifest-path extensions/al-debugger/Cargo.toml --release --target wasm32-wasip2
bash scripts/check-zed-wasm-component.sh "${CARGO_TARGET_DIR:-extensions/al-debugger/target}/wasm32-wasip2/release/zed_al_debugger.wasm"
```
