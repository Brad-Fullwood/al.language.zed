#!/usr/bin/env bash
# Runs INSIDE the container. Installs the prebuilt AL extension into this
# container's Zed, launches Zed headless under cage, trusts the project (so the
# language server activates), screenshots the window, and reports whether
# al-lsp came up. Driven by env vars (all optional):
#   PROJ_SUBDIR  repo-relative project to open   (default: the bundled fixture)
#   OPEN_FILE    project-relative .al file        (default: src/HelloWorld.al)
#   OUT          screenshot path                  (default: /out/zed.png)
#   SETTLE       secs to wait before trusting     (default: 16)
#   POST         secs after trust for LSP/paint   (default: 14)
#   KEYS         extra shell run after trust (e.g. 'wtype -M ctrl -k p -m ctrl')
#   ZED_SETTINGS_JSON  a Zed settings.json to use (theme, LSP settings)
#   EXT_PROJ     absolute project dir mounted from outside the repo (overrides PROJ_SUBDIR)
#   AL_SOURCE_INDEX  container path of a mounted source-index store, copied into al-lsp's data dir
#   AL_SETTINGS_SENTINEL  1 pre-creates al-lsp's .settings-prompt-shown file so the "Apply recommended AL
#                development settings?" notification does not cover the shots
#   ZED_SHELL    login shell Zed starts servers through, `fish` or `bash`
# Writes next to OUT: zed.txt (the text in the frame) and zed.state (see frame.sh).
# Exits non-zero when Zed did not start or the frame could not be taken.
set -uo pipefail
# shellcheck source=frame.sh disable=SC1091
source "$(dirname "${BASH_SOURCE[0]}")/frame.sh"
REPO=${REPO:-/repo}
PROJ_SUBDIR=${PROJ_SUBDIR:-crates/al-test-harness/data/test_al_project}
OPEN_FILE=${OPEN_FILE:-src/HelloWorld.al}
OUT=${OUT:-${OUTD:-/out}/zed.png}
SETTLE=${SETTLE:-16}
POST=${POST:-14}

export XDG_RUNTIME_DIR=/tmp/xdg
mkdir -p "$XDG_RUNTIME_DIR"; chmod 700 "$XDG_RUNTIME_DIR"

echo "=== installing prebuilt AL extension (non-dev) into this container's Zed ==="
EXT="$HOME/.local/share/zed/extensions"
rm -rf "$EXT/installed/al"; mkdir -p "$EXT/installed/al/grammars"
cp    "$REPO/extension.toml"   "$EXT/installed/al/"
cp    "$REPO/extension.wasm"   "$EXT/installed/al/"
cp    "$REPO/grammars/al.wasm" "$EXT/installed/al/grammars/"
cp -R "$REPO/languages"        "$EXT/installed/al/"
cp -R "$REPO/themes"           "$EXT/installed/al/"
cp -R "$REPO/snippets"         "$EXT/installed/al/"
cp -R "$REPO/debug_adapter_schemas" "$EXT/installed/al/"
# index.json is generated on the host (gen-zed-index, Rust) and mounted in — the
# container ships no Python. Fall back to letting Zed regenerate it if absent.
if [ -n "${ZED_INDEX_JSON:-}" ] && [ -f "$ZED_INDEX_JSON" ]; then
  cp "$ZED_INDEX_JSON" "$EXT/index.json"
  echo "  index.json: provided by host gen-zed-index"
else
  echo "  index.json: not provided — Zed will regenerate from installed/"
fi
echo "  extension.wasm: $(stat -c%s "$EXT/installed/al/extension.wasm") bytes"

if [ -n "${ZED_SETTINGS_JSON:-}" ] && [ -f "$ZED_SETTINGS_JSON" ]; then
  mkdir -p "$HOME/.config/zed"
  cp "$ZED_SETTINGS_JSON" "$HOME/.config/zed/settings.json"
  echo "  settings.json: provided"
fi

if [ -n "${AL_SOURCE_INDEX:-}" ]; then
  # al-lsp refuses a store that is a symbolic link or owned by another user (source_cache.rs
  # private_to_this_user), and mounting onto ~/.local/share/al-lsp/source-index makes podman create
  # ~/.local/share root-owned. So the read-only mount at $AL_SOURCE_INDEX is copied into a private dir.
  store="${XDG_DATA_HOME:-$HOME/.local/share}/al-lsp/source-index"
  mkdir -p "$store" && chmod 700 "$store"
  cp -f "$AL_SOURCE_INDEX"/*.summary "$store"/ && chmod 600 "$store"/*.summary
  echo "  source index store: $(find "$store" -maxdepth 1 -name '*.summary' | wc -l) entries copied"
fi
if [ "${AL_SETTINGS_SENTINEL:-}" = 1 ]; then
  # Same path al-lsp checks: <user data dir>/al-lsp/.settings-prompt-shown
  mkdir -p "${XDG_DATA_HOME:-$HOME/.local/share}/al-lsp"
  : > "${XDG_DATA_HOME:-$HOME/.local/share}/al-lsp/.settings-prompt-shown"
  echo "  settings prompt sentinel: created"
fi

echo "=== managed al-lsp in the extension work dir (what make install writes) ==="
# The extension resolves dev/al-lsp in its work dir first and does not look at
# PATH. cp -p keeps size and mtime, which a dirty build's --version hashes.
DEV="$HOME/.local/share/zed/extensions/work/al/dev"
rm -rf "$HOME/.local/share/zed/extensions/work/al"; mkdir -p "$DEV"
BIN_DIR="${AL_E2E_BIN_DIR:-$REPO/target/debug}"
cp -p "$BIN_DIR/al-lsp" "$DEV/al-lsp" || exit 2
[ -x "$BIN_DIR/al-explorer" ] && cp -p "$BIN_DIR/al-explorer" "$DEV/al-explorer"
bridge="$BIN_DIR/bridge"
if [[ ! -s "$bridge/AlBridge.dll" ]]; then
  # shellcheck disable=SC2012 # newest by mtime needs ls -t, cargo build directory names hold no spaces
  bridge=$(ls -dt "$BIN_DIR"/build/al-semantic-*/out/bridge "$BIN_DIR"/build/al-semantic/*/out/bridge 2>/dev/null | head -1)
fi
[ -n "$bridge" ] && cp -Rp "$bridge" "$DEV/bridge"
"$DEV/al-lsp" --version > "$DEV/BUILD" || exit 2
echo "  dev/BUILD: $(cat "$DEV/BUILD")"
if [ "${ZED_SHELL:-}" = fish ]; then
  export SHELL=/usr/bin/fish
  echo "  login shell: $SHELL"
fi
echo "=== writable copy of project under test ==="
copy_project

if [[ -n "${AL_TOOL_PATH:-}" ]]; then
  export PATH="$DOTNET_ROOT:$DEV:$PATH"
  dotnet --list-runtimes || exit 2
  # Keep compiler output outside the project so the server sees only source inputs.
  dotnet "$AL_TOOL_PATH/alc.dll" /project:/tmp/proj /packagecachepath:/tmp/proj/.alpackages \
    /out:/tmp/control.app > /out/artifact-compiler.txt 2>&1
  rc=$?
  cat /out/artifact-compiler.txt
  # An invalid fixture is useful for inspecting editor diagnostics.
  if [[ $rc != 0 ]] && ! grep -Eq 'error AL[0-9]+' /out/artifact-compiler.txt; then exit 2; fi
fi

echo "=== launch Zed under cage (headless wlroots) ==="
# WAYLAND_DEBUG logs each window title, and the title names the active file.
# Positional parameters are intentionally expanded by the isolated child shell.
# shellcheck disable=SC2016
cage -- bash -c 'WAYLAND_DEBUG=client zed-editor "$1" "$2"; sleep 600' \
  _ /tmp/proj "/tmp/proj/$OPEN_FILE" > /tmp/zed.raw.log 2>&1 &
CAGE_PID=$!
sock=""
for _ in {1..25}; do
  for candidate in "$XDG_RUNTIME_DIR"/wayland-*; do
    [ -S "$candidate" ] || continue
    sock="$candidate"
    break
  done
  [ -n "$sock" ] && break; sleep 1
done
[ -z "$sock" ] && { echo "NO COMPOSITOR"; cat /tmp/zed.raw.log; exit 1; }
WAYLAND_DISPLAY=$(basename "$sock")
export WAYLAND_DISPLAY
echo "  WAYLAND_DISPLAY=$WAYLAND_DISPLAY"

echo "=== render ($SETTLE s) -> trust project (Enter, retried until LSP starts) ==="
sleep "$SETTLE"
# "Trust and Continue" (Enter) unlocks language servers. Retry until al-lsp
# actually spawns — a single keypress can miss if the dialog paints late.
for attempt in 1 2 3 4 5 6; do
  wtype -k Return 2>/dev/null
  sleep 3
  if grep -q -- --stdio < <(pgrep -af al-lsp); then
    echo "  trusted — al-lsp started after $attempt Enter attempt(s)"
    break
  fi
done
LSP_LOG="${XDG_DATA_HOME:-$HOME/.local/share}/al-lsp/logs/al-lsp.log"
packages_loaded() { grep -o 'Staged symbol packages.* loaded=[0-9]*' "$LSP_LOG" 2>/dev/null | tail -1 | grep -o '[0-9]*$' || echo 0; }
if compgen -G "/tmp/proj/.alpackages/*.app" > /dev/null; then
  for _ in {1..60}; do [ "$(packages_loaded)" -gt 0 ] && break; sleep 1; done
fi
sleep "$POST"
keys_rc=0
if [[ -n "${KEYS:-}" ]]; then
  echo "  extra keys: $KEYS"
  eval "$KEYS"
  keys_rc=$?
  sleep 3
fi

take_frame "$OUT"; shot_rc=$?
grep -av '^\[ *[0-9]*\.[0-9]*\] ' /tmp/zed.raw.log > /tmp/zed.log
# The title is "proj", a dash and the name of the active file.
title=$(grep -ao 'set_title(".*")' /tmp/zed.raw.log | tail -1 | sed 's/^set_title("//; s/")$//')
case "$title" in "proj "*) active=${title#proj } active=${active#* } ;; *) active="" ;; esac
symbols="$(packages_loaded) of $(package_count) packages loaded"
[ "$(package_count)" -gt 0 ] && [ "$(packages_loaded)" -eq "$(package_count)" ] && symbols=loaded
write_state "$OUT" "$active" "$symbols"
lsp_count=$(pgrep -af 'al-lsp' | grep -c -- --stdio)
echo "AL_LSP_PROCS: $lsp_count stdio server(s) running"
# The server must be the managed copy, not a downloaded release.
dev_count=$(pgrep -af 'extensions/work/al/dev/al-lsp' | grep -c -- --stdio)
echo "AL_LSP_DEV: $dev_count stdio server(s) from dev/"
echo "=== al-lsp processes and how Zed started them ==="
lsp_pids=$(pgrep -d, -f 'al-lsp' || true)
if [ -n "$lsp_pids" ]; then ps -o pid,ppid,args -p "$lsp_pids"; fi
echo "=== zed.log (al / lsp / extension / error) ==="
grep -iE "al-lsp|extension|language server|grammar|fail|error|panic" /tmp/zed.log | tail -20
if [ "$lsp_count" -eq 0 ]; then
  echo "=== zed.log tail (LSP did not start) ==="
  tail -120 /tmp/zed.log
  echo "=== Zed application-log tails ==="
  while IFS= read -r app_log; do
    echo "--- $app_log"
    tail -120 "$app_log"
  done < <(find "$HOME/.local/share/zed" -type f \
    \( -iname '*.log' -o -iname 'zed.log' \) -print 2>/dev/null | sort)
fi
if [ -n "${OUTD:-}" ]; then
  cp /tmp/zed.log "$OUTD/zed.log"
  app_log=$(find "$HOME/.local/share/zed" -type f \
    \( -iname '*.log' -o -iname 'zed.log' \) -print 2>/dev/null \
    | sort | tail -1)
  [ -z "$app_log" ] || cp "$app_log" "$OUTD/zed-app.log"
fi
stop_cage "$CAGE_PID"
if [[ -n "${AL_TOOL_PATH:-}" && $keys_rc -ne 0 ]]; then exit "$keys_rc"; fi
exit "$shot_rc"
