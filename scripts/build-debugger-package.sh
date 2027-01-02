#!/usr/bin/env bash
# Run from the checkout root in the existing WASM job. Share the dependency
# cache with zed-al, but build the isolated package with its own lockfile.
set -euo pipefail
manifest=extensions/al-debugger/Cargo.toml
cargo fetch --locked --manifest-path "$manifest"
python3 scripts/check-debugger-package.py
cargo build --locked --offline --manifest-path "$manifest" --target-dir target --target wasm32-wasip2 --release
mkdir -p extension-wasm
python3 scripts/check-debugger-package.py --bundle \
    target/wasm32-wasip2/release/zed_al_debugger.wasm extension-wasm/al-debugger.zip "$@"
