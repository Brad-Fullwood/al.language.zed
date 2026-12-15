#!/usr/bin/env bash
# Runs INSIDE the container. Launches VS Code (Microsoft build) headless under
# cage with the Microsoft AL extension, opens the same AL project/file as the
# Zed runner, and screenshots it — the reference editor for side-by-side
# comparison against the Zed extension. Driven by the same env vars as
# run-zed.sh (PROJ_SUBDIR, EXT_PROJ, OPEN_FILE, OUT, POST), plus READY, the
# seconds to wait for the file and the AL server (default 180).
# The extension in vscode-probe opens the file and reports what VS Code shows.
# Writes next to OUT: vscode.txt (the text in the frame) and vscode.state (see
# frame.sh). Exits non-zero when VS Code did not start or no frame was taken.
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=frame.sh disable=SC1091
source "$HERE/frame.sh"
REPO=${REPO:-/repo}
PROJ_SUBDIR=${PROJ_SUBDIR:-crates/al-test-harness/data/test_al_project}
OPEN_FILE=${OPEN_FILE:-src/HelloWorld.al}
OUT=${OUT:-${OUTD:-/out}/vscode.png}
READY=${READY:-180}
POST=${POST:-6}

export XDG_RUNTIME_DIR=/tmp/xdg-vscode   # a socket of its own, run-zed.sh uses /tmp/xdg
mkdir -p "$XDG_RUNTIME_DIR"; chmod 700 "$XDG_RUNTIME_DIR"

echo "=== writable copy of project + baked AL extension ==="
copy_project
EXTDIR="$HOME/.vscode-exts"
rm -rf "$EXTDIR"; cp -r /opt/vscode-exts "$EXTDIR" 2>/dev/null || mkdir -p "$EXTDIR"
cp -r "$HERE/vscode-probe" "$EXTDIR/harness.probe-0.0.1"
rm -f "$EXTDIR/extensions.json"   # VS Code writes it again from the folders
echo "  extensions: $(code --extensions-dir="$EXTDIR" --list-extensions 2>/dev/null | tr '\n' ' ')"

echo "=== pre-seed VS Code settings (suppress welcome/telemetry) ==="
USERDIR=/tmp/vsuser/User
mkdir -p "$USERDIR"
cat > "$USERDIR/settings.json" <<'JSON'
{
  "workbench.startupEditor": "none",
  "telemetry.telemetryLevel": "off",
  "update.mode": "none",
  "workbench.colorTheme": "Default Dark Modern",
  "chat.hideSetup": true,
  "chat.commandCenter.enabled": false,
  "workbench.welcome.enabled": false,
  "workbench.welcomePage.walkthroughs.openOnInstall": false,
  "security.workspace.trust.enabled": false,
  "extensions.autoCheckUpdates": false,
  "al.showHomeAtStartup": false,
  "git.enabled": false,
  "window.menuBarVisibility": "toggle"
}
JSON

# Run VS Code as an X11 (XWayland) client: unlike native-Wayland Zed, Electron
# does not accept the wlroots virtual keyboard. cage composites the XWayland
# surface into the same Wayland output, so grim still captures it.
echo "=== launch VS Code under cage (XWayland, headless) ==="
export AL_PROBE_FILE="/tmp/proj/$OPEN_FILE" AL_PROBE_STATE=/tmp/vscode-probe.state
# Positional parameters are intentionally expanded by the isolated child shell.
# shellcheck disable=SC2016
cage -- bash -c '
  /opt/vscode/code --no-sandbox --disable-gpu --disable-workspace-trust --skip-welcome \
    --ozone-platform=x11 --user-data-dir=/tmp/vsuser --extensions-dir="$1" \
    --disable-extension github.copilot --disable-extension github.copilot-chat \
    "$2" "$3"
  sleep 600
' _ "$EXTDIR" /tmp/proj "/tmp/proj/$OPEN_FILE" > /tmp/code.log 2>&1 &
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
[ -z "$sock" ] && { echo "NO COMPOSITOR"; cat /tmp/code.log; exit 1; }
WAYLAND_DISPLAY=$(basename "$sock")
export WAYLAND_DISPLAY
echo "  WAYLAND_DISPLAY=$WAYLAND_DISPLAY"

echo "=== wait for $OPEN_FILE and the AL server (up to $READY s) ==="
probe() { sed -n "s/^$1=//p" "$AL_PROBE_STATE" 2>/dev/null; }
waited=0
until [ "$(probe ready)" = 1 ] || [ "$waited" -ge "$READY" ]; do sleep 1; waited=$((waited + 1)); done
echo "  ready=$(probe ready) after $waited s"
sleep "$POST"

before=$(probe active_file)
take_frame "$OUT"; shot_rc=$?
sleep 2   # the probe writes its state every second
active=$(probe active_file)
[ "$active" = "$before" ] || active="$before, then $active"
write_state "$OUT" "${active#/tmp/proj/}" "$(probe symbols)"
echo "AL_EXT_PRESENT: $(code --extensions-dir="$EXTDIR" --list-extensions 2>/dev/null | grep -c ms-dynamics-smb.al)"
echo "=== code.log tail ==="; grep -iE "extensionHost|ms-dynamics|error|al " /tmp/code.log | tail -8
stop_cage "$CAGE_PID"
exit "$shot_rc"
