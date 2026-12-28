#!/usr/bin/env bash
# Drive the AL Zed extension inside a REAL, headless editor GUI running in an
# isolated Podman container — never touches the host Wayland session. Installs
# the prebuilt extension, opens an AL project, trusts it so the language server
# activates, and screenshots the editor. Can also drive VS Code (+ Microsoft's
# AL extension) and produce a side-by-side comparison. Primary agent entry point.
#
#   drive.sh                              # screenshot the AL extension in Zed
#   drive.sh --file src/Table50100.al     # a different AL file
#   drive.sh --vscode                     # screenshot the same file in VS Code
#   drive.sh --compare                    # Zed | VS Code side-by-side PNG
#   drive.sh --out /tmp/shot.png          # screenshot destination
#   drive.sh --build-image                # force-rebuild the container image first
#   drive.sh --keys 'wtype -M ctrl -k p'  # extra wtype interaction (Zed mode)
#   drive.sh --zed-settings my.json       # Zed settings.json to use (theme, LSP settings)
#   drive.sh --proj-dir DIR               # open a project outside the repo (copied, never written back)
#   drive.sh --keys-file steps.sh         # script run in the container after trust, may call
#                                         #   wtype and `grim /out/shot-NAME.png` (copied next to --out)
#   drive.sh --proj-rw                    # mount the --proj-dir project read-write at /extproj (default is read-only)
#   drive.sh --mount HOST:CONT            # extra read-only mount (e.g. a dotnet runtime), repeatable
#   drive.sh --env NAME                   # pass the host's value of NAME into the container (e.g. BC_ACCESS_TOKEN
#                                         #   for a debug session), repeatable, the value stays off the command line
#   drive.sh --source-index DIR           # a prebuilt al-lsp source-index store (host dir) linked as the container's <data dir>/al-lsp/source-index
#   drive.sh --no-settings-prompt         # pre-create al-lsp's .settings-prompt-shown file in the container
#   drive.sh --toolchain                  # read-only DOTNET_ROOT and AL_TOOL_PATH, requires --symbols
#   drive.sh --prebuilt                   # use prepared WASM and binaries from Cargo's target directory
#   drive.sh --prebuilt --extension-wasm PATH   # use a separately built Zed component
#   drive.sh --bin-dir DIR                # test installed/staged al-lsp, al-explorer and bridge together
#   drive.sh --symbols DIR                # symbol packages for a project that has none in .alpackages
#   drive.sh --line TEXT                  # text that must be readable in the frame (default: one of the
#                                         #   longest lines at the top of the file)
#
# Two verdicts are printed. PICTURE: the container succeeded and made the frame
# in this run. BEHAVIOUR: the frame shows the file, and the servers and symbols
# are right. Both must pass for exit code 0. A failed run leaves no picture at
# --out, its frames and log are kept as NAME.failed.png and NAME.failed.log.
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../../.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
[[ "$TARGET_DIR" == /* ]] || TARGET_DIR="$PWD/$TARGET_DIR"
export CARGO_TARGET_DIR="$TARGET_DIR"
BIN_DIR=""
IMG="${AL_ZED_IMAGE:-al-zed:latest}"
MODE="zed"
OPEN_FILE="src/HelloWorld.al"
OUT=""
BUILD_IMAGE=0
TOOLCHAIN=0
PREBUILT=0
EXTENSION_WASM=""
GRAMMAR_WASM="$ROOT/grammars/al.wasm"
KEYS=""
PROJ=""   # repo-relative project subdir to open (default: the bundled fixture in run-zed.sh)
PROJ_DIR=""      # absolute project dir outside the repo
KEYS_FILE=""     # script mounted at /out/keys.sh and run after trust
PROJ_MODE="ro"   # --proj-rw sets rw
EXTRA_ENV_FLAGS=() # extra podman -e arguments
MOUNTS=()        # extra podman -v arguments
SYMBOLS=""       # folder of .app packages for both editors
LINE=""          # text the frame must show
ZED_SETTINGS=""  # a settings.json for the Zed under test (theme, LSP settings)

while [[ $# -gt 0 ]]; do
  case "$1" in
    --vscode)      MODE="vscode"; shift ;;
    --compare)     MODE="compare"; shift ;;
    --file)        OPEN_FILE="$2"; shift 2 ;;
    --out)         OUT="$2"; shift 2 ;;
    --toolchain)   TOOLCHAIN=1; shift ;;
    --prebuilt)    PREBUILT=1; shift ;;
    --extension-wasm) EXTENSION_WASM="$(realpath -e "$2")" || exit 2; shift 2 ;;
    --bin-dir)     BIN_DIR="$(cd "$2" && pwd -P)" || exit 2; shift 2 ;;
    --build-image) BUILD_IMAGE=1; shift ;;
    --keys)        KEYS="$2"; shift 2 ;;
    --proj)        PROJ="$2"; shift 2 ;;
    --proj-dir)    PROJ_DIR="$(cd "$2" && pwd)" || exit 2; shift 2 ;;
    --keys-file)   KEYS_FILE="$2"; shift 2 ;;
    --proj-rw)     PROJ_MODE="rw"; shift ;;
    --mount)       MOUNTS+=(-v "$2:ro"); shift 2 ;;
    --env)         [[ "$2" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || { echo "--env takes a variable name"; exit 2; }
                   EXTRA_ENV_FLAGS+=(-e "$2"); shift 2 ;;
    --zed-settings) ZED_SETTINGS="$2"; shift 2 ;;
    --symbols)     SYMBOLS="$(cd "$2" && pwd)" || exit 2; shift 2 ;;
    --line)        LINE="$2"; shift 2 ;;
    --source-index) MOUNTS+=(-v "$2:/srcindex:ro"); EXTRA_ENV_FLAGS+=(-e AL_SOURCE_INDEX=/srcindex); shift 2 ;;
    --no-settings-prompt) EXTRA_ENV_FLAGS+=(-e AL_SETTINGS_SENTINEL=1); shift ;;
    *) echo "unknown arg: $1"; exit 2 ;;
  esac
done
case "$MODE" in
  zed)     SCRIPT=/opt/al/run-zed.sh;     RESULT=zed.png;     : "${OUT:=$ROOT/target/zed-extension-screenshot.png}" ;;
  vscode)  SCRIPT=/opt/al/run-vscode.sh;  RESULT=vscode.png;  : "${OUT:=$ROOT/target/vscode-screenshot.png}" ;;
  compare) SCRIPT=/opt/al/compare.sh;     RESULT=compare.png; : "${OUT:=$ROOT/target/al-editor-compare.png}" ;;
esac
if [[ -n "$EXTENSION_WASM" && ( "$MODE" == vscode || $PREBUILT != 1 ) ]]; then
  echo "ERROR: --extension-wasm requires --prebuilt and Zed"; exit 2
fi
if [[ "$MODE" == vscode && -n "$KEYS$KEYS_FILE" ]]; then
  echo "ERROR: --keys and --keys-file require Zed"; exit 2
fi
if [[ -n "$SYMBOLS" ]]; then
  compgen -G "$SYMBOLS/*.app" > /dev/null || { echo "no .app packages in $SYMBOLS"; exit 2; }
  MOUNTS+=(-v "$SYMBOLS:/symbols:ro")
fi

if [[ $TOOLCHAIN == 1 ]]; then
  [[ "$MODE" != vscode && -n "$SYMBOLS" && -n "${DOTNET_ROOT:-}" && -n "${AL_TOOL_PATH:-}" &&
     -x "$DOTNET_ROOT/dotnet" && -f "$AL_TOOL_PATH/alc.dll" ]] || {
    echo "ERROR: --toolchain needs Zed, --symbols DIR, DOTNET_ROOT with dotnet and AL_TOOL_PATH with alc.dll"
    exit 2
  }
  MOUNTS+=(-v "$(realpath "$DOTNET_ROOT"):/opt/dotnet:ro" -v "$(realpath "$AL_TOOL_PATH"):/opt/alc:ro")
  EXTRA_ENV_FLAGS+=(-e DOTNET_ROOT=/opt/dotnet -e AL_TOOL_PATH=/opt/alc -e DOTNET_PROCESSOR_COUNT=4)
fi

# A picture of an earlier run must not pass for this one.
OUT_DIR="$(dirname "$OUT")"
case "$MODE" in
  compare) FRAMES=(zed vscode); PICTURES=("$OUT" "$OUT_DIR/zed.png" "$OUT_DIR/vscode.png") ;;
  *)       FRAMES=("$MODE");    PICTURES=("$OUT") ;;
esac
for f in "${PICTURES[@]}"; do rm -f "$f" "${f%.png}.failed.png"; done
rm -f "${OUT%.png}.failed.log"

# 0. Build fresh gitignored extension artifacts from the current source. Zed
#    compiles Rust extensions for wasm32-wasip2; using a stale artifact (or a
#    wasm32-wasip1 core module) can make a screenshot look highlighted while
#    the extension code and every LSP/DAP/MCP adapter actually failed to load.
if [[ -n "$BIN_DIR" && ! -x "$BIN_DIR/al-lsp" ]]; then
  echo "ERROR: --bin-dir lacks an executable al-lsp"; exit 2
fi
if [[ "$MODE" != vscode && $PREBUILT == 1 ]]; then
  BIN_DIR="${BIN_DIR:-$TARGET_DIR/debug}"
  EXTENSION_WASM="${EXTENSION_WASM:-$ROOT/extension.wasm}"
  "$ROOT/scripts/check-zed-wasm-component.sh" "$EXTENSION_WASM" || exit 1
  [[ -s "$GRAMMAR_WASM" && -x "$BIN_DIR/al-lsp" &&
     -x "$TARGET_DIR/debug/gen-zed-index" ]] || { echo "ERROR: incomplete prebuilt extension"; exit 2; }
elif [[ "$MODE" != vscode ]]; then
  command -v tree-sitter >/dev/null 2>&1 || {
    echo "ERROR: tree-sitter CLI is required to build the current grammar WASM."
    exit 1
  }
  echo "=== building current Zed extension + grammar WASM artifacts ==="
  # A dev installation can point at this checkout. Build into the target
  # directory so an isolated test never replaces the host editor's extension.
  EXTENSION_WASM="$TARGET_DIR/wasm32-wasip2/release/zed_al.wasm"
  GRAMMAR_WASM="$TARGET_DIR/editor-e2e/al.wasm"
  (
    cd "$ROOT" &&
      rustup target add wasm32-wasip2 >/dev/null &&
      cargo build -q -p zed-al --target wasm32-wasip2 --release
  ) || { echo "Zed extension component build failed"; exit 1; }
  mkdir -p "$(dirname "$GRAMMAR_WASM")" || exit 1
  (
    cd "$ROOT/tree-sitter-al" &&
      tree-sitter build --wasm --output "$GRAMMAR_WASM"
  ) || { echo "Zed grammar WASM build failed"; exit 1; }
  "$ROOT/scripts/check-zed-wasm-component.sh" "$EXTENSION_WASM" || {
    echo "The freshly built Rust extension is not loadable by current Zed."
    exit 1
  }
  # Ask Cargo to check freshness even when an older al-lsp exists. Only
  # --prebuilt and an explicit --bin-dir intentionally skip this step.
  if [[ -z "$BIN_DIR" ]]; then
    echo "=== building al-lsp (needed by the extension inside Zed) ==="
    BIN_DIR="$TARGET_DIR/debug"
    features=()
    if [[ $TOOLCHAIN == 1 ]]; then features=(--features semantic); fi
    ( cd "$ROOT" && cargo build -p al-lsp --bin al-lsp "${features[@]}" ) || { echo "al-lsp build failed"; exit 1; }
  fi
fi

# 1. Container image.
if [[ $BUILD_IMAGE -eq 1 ]] || ! podman image exists "$IMG"; then
  echo "=== building container image $IMG (downloads Zed + VS Code; slow first time) ==="
  podman build -t "$IMG" -f "$HERE/container/Containerfile" "$HERE/container" || { echo "image build failed"; exit 1; }
fi

# 2. Generate Zed's extension index on the host (Rust bin — the container has no
#    Python). Zed modes consume it; VS-Code-only mode does not need it.
OUTDIR="$(mktemp -d /tmp/al-editor-shot.XXXXXX)"
LOG="$(mktemp)"
INDEX_ENV=()
if [[ "$MODE" != "vscode" ]]; then
  echo "=== generating Zed extensions/index.json (gen-zed-index) ==="
  if [[ $PREBUILT == 1 ]]; then
    "$TARGET_DIR/debug/gen-zed-index" "$ROOT"
  else
    ( cd "$ROOT" && cargo run -q -p al-test-harness --bin gen-zed-index -- "$ROOT" )
  fi > "$OUTDIR/zed-index.json" \
    || { echo "gen-zed-index failed"; exit 1; }
  INDEX_ENV=(-e ZED_INDEX_JSON=/out/zed-index.json)
  if [[ -n "${ZED_SETTINGS:-}" ]]; then
    cp "$ZED_SETTINGS" "$OUTDIR/zed-settings.json" || { echo "cannot read $ZED_SETTINGS"; exit 2; }
    INDEX_ENV+=(-e ZED_SETTINGS_JSON=/out/zed-settings.json)
  fi
fi

EXTRA_ENV=()
# The image tag is shared between checkouts, so the scripts come from this one.
MOUNTS+=(-v "$HERE/container:/opt/al:ro")
# A separate read-only mount also covers out-of-tree Cargo builds, without
# writing a target symlink into the checkout or changing the host install.
if [[ "$MODE" != vscode ]]; then
  BIN_DIR="$(cd "$BIN_DIR" && pwd -P)" || exit 2
  # Absolute paths differ inside the container. Compare the three digests
  # in the same order as run-zed.sh, recorded before mounting the files.
  expected_zed=$(sha256sum "$BIN_DIR/al-lsp" "$EXTENSION_WASM" "$GRAMMAR_WASM" | cut -d' ' -f1) || exit 2
  MOUNTS+=(-v "$BIN_DIR:/opt/al-bin:ro")
  MOUNTS+=(-v "$EXTENSION_WASM:/opt/extension.wasm:ro" -v "$GRAMMAR_WASM:/opt/al.wasm:ro")
  EXTRA_ENV+=(-e AL_E2E_BIN_DIR=/opt/al-bin -e AL_E2E_EXTENSION_WASM=/opt/extension.wasm -e AL_E2E_GRAMMAR_WASM=/opt/al.wasm)
fi
if [[ -n "$PROJ_DIR" ]]; then
  MOUNTS+=(-v "$PROJ_DIR:/extproj:$PROJ_MODE"); EXTRA_ENV+=(-e EXT_PROJ=/extproj)
fi
if [[ -n "$KEYS_FILE" ]]; then
  cp "$KEYS_FILE" "$OUTDIR/keys.sh" || { echo "cannot read $KEYS_FILE"; exit 2; }
  KEYS="bash /out/keys.sh"
fi

# 3. Run the editor(s) headless in the container.
echo "=== running headless $MODE (isolated container; your desktop is untouched) ==="
podman run --rm --userns=keep-id \
  -v "$ROOT":/repo:ro -v "$OUTDIR":/out:rw \
  -e OPEN_FILE="$OPEN_FILE" -e OUTD=/out "${INDEX_ENV[@]}" "${EXTRA_ENV[@]}" "${EXTRA_ENV_FLAGS[@]}" "${MOUNTS[@]}" ${KEYS:+-e KEYS="$KEYS"} ${PROJ:+-e PROJ_SUBDIR="$PROJ"} ${ZED_SHELL:+-e ZED_SHELL="$ZED_SHELL"} \
  "$IMG" "$SCRIPT" 2>&1 | tee "$LOG"
container_rc=${PIPESTATUS[0]}

# 4. Judge the run before its files are collected.
picture=PASS; behaviour=PASS
bad_picture()   { echo "FAIL: $*"; picture=FAIL; }
bad_behaviour() { echo "FAIL: $*"; behaviour=FAIL; }
state() { sed -n "s/^$2=//p" "$OUTDIR/$1.state" 2>/dev/null; }
count() { sed -n "s/^$1: \([0-9][0-9]*\) .*/\1/p" "$LOG" | tail -1; }
letters() { tr -cd '[:alnum:]' | tr '[:upper:]' '[:lower:]'; }   # tesseract drops spaces and quotes

# Lines below the object header, longest first. The header is in the breadcrumbs too.
candidate_lines() {
  if [[ -n "$LINE" ]]; then echo "$LINE"; return; fi
  local project="$ROOT/${PROJ:-crates/al-test-harness/data/test_al_project}"
  sed -n '2,15p' "${PROJ_DIR:-$project}/$OPEN_FILE" 2>/dev/null | tr -d '\r' | sed 's/^[[:space:]]*//' |
    awk 'length >= 8 { print length "\t" $0 }' | sort -rn | head -5 | cut -f2- | cut -c1-30
}

# The first candidate line that every frame shows.
visible_line() {
  local line want f shown
  while IFS= read -r line; do
    want=$(letters <<< "$line"); [[ ${#want} -ge 6 ]] || continue
    shown=1
    for f in "${FRAMES[@]}"; do
      [[ -f "$OUTDIR/$f.txt" && "$(letters < "$OUTDIR/$f.txt")" == *"$want"* ]] || shown=0
    done
    [[ $shown -eq 1 ]] && { echo "$line"; return 0; }
  done < <(candidate_lines)
  return 1
}

if [[ -n "$KEYS" ]]; then
  keys_rc=$(cat "$OUTDIR/zed.keys-status" 2>/dev/null)
  if [[ ! $keys_rc =~ ^[0-9]+$ ]]; then
    bad_behaviour "Zed did not report the interaction result"
  elif [[ $keys_rc != 0 ]]; then
    bad_behaviour "Zed interaction exited with code $keys_rc"
    # The runner returns the script's status after saving the frame.
    if [[ "$MODE" == zed && $container_rc == "$keys_rc" ]]; then container_rc=0; fi
  fi
fi
[[ $container_rc -eq 0 ]] || bad_picture "the container ended with exit code $container_rc"
for f in "$RESULT" "${FRAMES[@]/%/.png}"; do
  [[ -s "$OUTDIR/$f" ]] || bad_picture "no $f from this run"
done

if [[ "$MODE" != vscode ]]; then
  if [[ ! -s "$OUTDIR/zed.sha256" || "$(cut -d' ' -f1 "$OUTDIR/zed.sha256")" != "$expected_zed" ]]; then
    bad_behaviour "Zed did not report the selected al-lsp, extension and grammar hashes"
  fi
  procs=$(count AL_LSP_PROCS); dev=$(count AL_LSP_DEV)
  [[ "$procs" == 1 ]] || bad_behaviour "${procs:-no} al-lsp servers run inside Zed, expected 1"
  [[ "$dev" == 1 ]]   || bad_behaviour "${dev:-no} al-lsp servers are the managed dev/ copy, expected 1"
fi
# A key script may leave another file or a menu on the screen.
if [[ -z "$KEYS" || "$MODE" == compare ]]; then
  for f in "${FRAMES[@]}"; do
    want="$OPEN_FILE"; [[ "$f" == zed ]] && want="$(basename "$OPEN_FILE")"   # Zed's title has the name only
    active="$(state "$f" active_file)"
    [[ "$active" == "$want" ]] || bad_behaviour "the active tab in $f is '$active', expected $want"
    [[ -s "$OUTDIR/$f.txt" ]] ||
      bad_behaviour "no text was read from the $f frame (an image without tesseract needs --build-image)"
  done
  if line=$(visible_line); then echo "VISIBLE_LINE: $line"
  else bad_behaviour "no known line of $OPEN_FILE is readable in: ${FRAMES[*]} (--line names one)"; fi
fi
if [[ $TOOLCHAIN == 1 && "$(state zed symbols)" != loaded ]]; then
  bad_behaviour "Zed symbol load: $(state zed symbols)"
fi
if [[ "$MODE" == compare ]]; then
  for f in zed vscode; do
    symbols="$(state "$f" symbols)"
    [[ "$symbols" == loaded ]] || bad_behaviour "symbols in $f: ${symbols:-unknown} (--symbols DIR provides packages)"
  done
  [[ -n "$(state zed packages)" && "$(state zed packages)" == "$(state vscode packages)" ]] ||
    bad_behaviour "the editors had different symbol packages: '$(state zed packages)' and '$(state vscode packages)'"
fi

# 5. Collect the files. A failed run keeps its frames under another name.
mkdir -p "$OUT_DIR"
kept=""; [[ $picture$behaviour == PASSPASS ]] || kept=.failed
[[ -f "$OUTDIR/$RESULT" ]] && cp "$OUTDIR/$RESULT" "${OUT%.png}$kept.png"
[[ -n "$kept" ]] && cp "$LOG" "${OUT%.png}$kept.log"
[[ -f "$OUTDIR/zed.log" ]] && cp "$OUTDIR/zed.log" "$OUT_DIR/zed-editor.log"
[[ -f "$OUTDIR/zed-app.log" ]] && cp "$OUTDIR/zed-app.log" "$OUT_DIR/zed-app.log"
[[ -f "$OUTDIR/zed-lsp.log" ]] && cp "$OUTDIR/zed-lsp.log" "$OUT_DIR/zed-lsp.log"
[[ -f "$OUTDIR/zed.sha256" ]] && cp "$OUTDIR/zed.sha256" "$OUT_DIR/zed.sha256"
for f in "$OUTDIR"/shot-*.png "$OUTDIR"/artifact-*; do [[ -f "$f" ]] && cp "$f" "$OUT_DIR/"; done   # artifact-*: files a --keys-file script copies to /out
[[ -f "$OUTDIR/dap.log" ]] && cp "$OUTDIR/dap.log" "$OUT_DIR/"
if [[ "$MODE" == "compare" ]]; then
  for f in zed vscode; do [[ -f "$OUTDIR/$f.png" ]] && cp "$OUTDIR/$f.png" "$OUT_DIR/$f$kept.png"; done
fi
rm -rf "$OUTDIR" "$LOG"

echo
echo "PICTURE: $picture"
echo "BEHAVIOUR: $behaviour"
if [[ -z "$kept" ]]; then
  echo "PASS ($MODE), screenshot: $OUT"
else
  echo "RESULT: FAIL, kept for diagnosis: ${OUT%.png}.failed.log and the .failed.png frames beside it"; exit 1
fi
