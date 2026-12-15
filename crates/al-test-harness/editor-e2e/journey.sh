#!/usr/bin/env bash
# Developer journey: replays a Business Central AL project from scaffold to publish and
# records every result in $OUT/results.tsv. Product failures are data, not script errors.
#
#   journey.sh [--out DIR] [--target-dir DIR] [--stages 1,2,5] [--offline] [--no-build]
#
# Only the CDX demo tenant is ever contacted. Exit 1 when any row is FAIL, 3 when no row is FAIL and
# a prerequisite was missing (an ABSENT row). README.md lists the variables and the prerequisites.
set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../../.." && pwd)"
TARGET_DIR="${JOURNEY_TARGET_DIR:-${CARGO_TARGET_DIR:-$ROOT/target}}"
OUT=""
STAGES="1,2,3,4,5,6,7,8,9,10"
OFFLINE=0
NO_BUILD=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --out) OUT="$2"; shift 2 ;;
    --target-dir) TARGET_DIR="$2"; shift 2 ;;
    --stages) STAGES="$2"; shift 2 ;;
    --offline) OFFLINE=1; shift ;;
    --no-build) NO_BUILD=1; shift ;;
    -h|--help) sed -n 2,9p "${BASH_SOURCE[0]}"; exit 0 ;;
    *) echo "unknown flag $1" >&2; exit 2 ;;
  esac
done

[[ -n "$OUT" ]] || OUT="$ROOT/target/journey-$(date +%Y%m%d-%H%M%S)"
# shellcheck source=journey/lib.sh disable=SC1091 # CI runs shellcheck without -x
source "$HERE/journey/lib.sh"
# The run deletes the project and the stage folders in $OUT, so $OUT has to be a folder it made.
journey_claim_dir "$OUT" output || exit 2
OUT="$(cd "$OUT" && pwd)"
LOGFILE="${JOURNEY_LOG:-$OUT/journey.log}"
PROJ="$OUT/proj"
ALX="$TARGET_DIR/debug/al-explorer"
ALLSP="$TARGET_DIR/debug/al-lsp"
ALC_DLL=""
HAVE_BRIDGE=0
export ROOT OUT PROJ TARGET_DIR ALX ALLSP ALC_DLL HAVE_BRIDGE OFFLINE

# drive.sh looks for $ROOT/target/debug/al-lsp
if [[ ! -e "$ROOT/target" ]]; then ln -s "$TARGET_DIR" "$ROOT/target"; fi

jlog() { printf '%s %s\n' "$(date +%H:%M)" "$*" >> "$LOGFILE"; }

# Stop the project daemon an earlier run left on $PROJ: it may come from other code than the binaries below.
if [[ -x "$ALX" && -f "$PROJ/app.json" ]]; then
  env -C "$PROJ" "$ALX" daemon-shutdown > /dev/null 2>&1 || true
fi

# Preflight: al-lsp, al-explorer and the harness bins must come from one HEAD. The daemon handshake compares
# the build hash baked in by crates/al-protocol/build.rs and refuses a daemon from other code. AL_BUILD_HASH
# pins that hash to HEAD for every build here (build.rs reruns when it changes, so no stale hash survives).
# Order matters: al-lsp with the `semantic` feature (the release feature set, it loads the .NET bridge) is
# built last. Checked with mtimes: building al-explorer or the harness bins does not relink al-lsp, but the
# last build wins if that changes.
BUILD_TAG="no-build"
# JOURNEY_HEAD_HASH pins the build identity when HEAD moves under the run (shared worktree).
HEAD_HASH="${JOURNEY_HEAD_HASH:-$(git -C "$ROOT" rev-parse --short=12 HEAD 2>/dev/null)}"
if [[ "$NO_BUILD" == 0 ]]; then
  export AL_BUILD_HASH="$HEAD_HASH" CARGO_INCREMENTAL=0 CARGO_TARGET_DIR="$TARGET_DIR"
  for b in "-p al-explorer" "-p al-test-harness --bins" "-p al-lsp --features semantic"; do
    # shellcheck disable=SC2086
    if ! (cd "$ROOT" && cargo build -q $b) > "$OUT/preflight-build.log" 2>&1; then
      echo "preflight: cargo build $b failed, see $OUT/preflight-build.log" >&2; tail -n 5 "$OUT/preflight-build.log" >&2; exit 2
    fi
  done
  BUILD_TAG="built HEAD=$HEAD_HASH dirty=$(git -C "$ROOT" status --porcelain --untracked-files=no | wc -l) al-lsp=semantic"
fi
for bin in "$ALX" "$ALLSP"; do
  [[ -x "$bin" ]] || { echo "missing binary $bin" >&2; exit 2; }
done
# The semantic bridge: al-lsp loads $(dirname al-lsp)/bridge/AlBridge.dll. Same copy as `make install`
# (Makefile install-files): the newest al-semantic build output. journey-lsp, journey-rpc and al-explorer
# all start this al-lsp, so stages 04 and 10 run with the bridge when a `semantic` build produced one.
# shellcheck disable=SC2012 # newest by mtime needs ls -t, cargo build directory names hold no spaces
BRIDGE_SRC=$(ls -dt "$TARGET_DIR"/debug/build/al-semantic-*/out/bridge "$TARGET_DIR"/debug/build/al-semantic/*/out/bridge 2>/dev/null | head -1 || true)
if [[ -n "$BRIDGE_SRC" && -f "$BRIDGE_SRC/AlBridge.dll" ]]; then
  rm -rf "$(dirname "$ALLSP")/bridge" && cp -rp "$BRIDGE_SRC" "$(dirname "$ALLSP")/bridge"
  HAVE_BRIDGE=1
  BUILD_TAG="$BUILD_TAG bridge=found"
  jlog "bridge: copied $BRIDGE_SRC beside $ALLSP"
else
  BUILD_TAG="$BUILD_TAG bridge=none"
  jlog "bridge: none found under $TARGET_DIR/debug/build (al-semantic-*/out/bridge or al-semantic/*/out/bridge), semantic checks run without it"
fi
if [[ -n "$HEAD_HASH" ]]; then
  for bin in "$ALX" "$ALLSP"; do
    grep -aqF -- "$HEAD_HASH" "$bin" || { echo "preflight: $bin does not carry build hash $HEAD_HASH (HEAD). al-lsp and al-explorer must be built from the same commit, run without --no-build." >&2; exit 2; }
  done
  lspver=$("$ALLSP" --version 2>&1)
  [[ "$lspver" == *"$HEAD_HASH"* ]] || { echo "preflight: '$lspver' does not name HEAD $HEAD_HASH, stale al-lsp" >&2; exit 2; }
  BUILD_TAG="$BUILD_TAG $lspver"
fi
# Clean results and project for this out dir. Per-stage folders are rewritten by the stages.
rm -rf "$PROJ" "$OUT/results.tsv" "$OUT/SUMMARY.md"
: > "$OUT/results.tsv"
for d in "$OUT"/[0-9][0-9]; do [[ -d "$d" ]] && rm -rf "$d"; done

for f in "$HERE"/journey/stage*.sh; do
  # shellcheck disable=SC1090
  [[ -f "$f" ]] && source "$f"
done

# Stages that connect to Business Central.
online_stage() { case "$1" in 2|8|9) return 0 ;; *) return 1 ;; esac; }

want() { [[ ",$STAGES," == *",$1,"* ]]; }

journey_prerequisites

jlog "journey start out=$OUT stages=$STAGES offline=$OFFLINE build: $BUILD_TAG"
for n in 1 2 3 4 5 6 7 8 9 10; do
  want "$n" || continue
  # Stage 8's app stays installed through stage 9, then goes before stage 10.
  [[ "$n" -ge 10 ]] && declare -F journey_cleanup > /dev/null && journey_cleanup
  nn=$(printf '%02d' "$n")
  mkdir -p "$OUT/$nn"
  if [[ "$OFFLINE" == 1 && "$n" == 2 && -n "${JOURNEY_SYMBOLS:-}" ]]; then
    journey_copy_symbols
    continue
  fi
  if [[ "$OFFLINE" == 1 ]] && online_stage "$n"; then
    record "$nn" stage SKIP "offline: stage connects to Business Central"
    continue
  fi
  if ! declare -F "stage_$nn" > /dev/null; then
    record "$nn" stage SKIP "stage not implemented"
    continue
  fi
  jlog "stage $nn start"
  "stage_$nn"
  jlog "stage $nn end: $(awk -F'\t' -v s="$nn" '$1==s{c[$3]++} END{printf "PASS=%d FAIL=%d ANSWERED=%d REFUSED=%d NIGGLE=%d SKIP=%d ABSENT=%d", c["PASS"],c["FAIL"],c["ANSWERED"],c["REFUSED"],c["NIGGLE"],c["SKIP"],c["ABSENT"]}' "$OUT/results.tsv")"
done

declare -F journey_cleanup > /dev/null && journey_cleanup

{
  echo "# Journey summary"
  echo
  echo "Out: $OUT"
  echo
  echo "PASS: the output holds what the row asks for. ANSWERED: the command ended as documented and nothing"
  echo "checked what it printed. REFUSED: the command said no, as documented. NIGGLE: worth a look."
  echo "SKIP: not run. ABSENT: not run, a prerequisite is missing on this machine."
  echo
  echo "| Stage | PASS | ANSWERED | REFUSED | FAIL | NIGGLE | SKIP | ABSENT |"
  echo "| --- | --- | --- | --- | --- | --- | --- | --- |"
  awk -F'\t' '{c[$1,$3]++; s[$1]=1} END{for (k in s) printf "%s\t%d\t%d\t%d\t%d\t%d\t%d\t%d\n", k, c[k,"PASS"], c[k,"ANSWERED"], c[k,"REFUSED"], c[k,"FAIL"], c[k,"NIGGLE"], c[k,"SKIP"], c[k,"ABSENT"]}' "$OUT/results.tsv" \
    | sort | awk -F'\t' '{printf "| %s | %s | %s | %s | %s | %s | %s | %s |\n", $1,$2,$3,$4,$5,$6,$7,$8}'
  echo
  echo "## Non-PASS rows"
  echo
  echo "| Stage.Item | Status | Note |"
  echo "| --- | --- | --- |"
  awk -F'\t' '$3!="PASS"{gsub(/\|/,"/",$4); printf "| %s.%s | %s | %s |\n", $1,$2,$3,$4}' "$OUT/results.tsv"
} > "$OUT/SUMMARY.md"

fails=$(awk -F'\t' '$3=="FAIL"' "$OUT/results.tsv" | wc -l)
absent=$(awk -F'\t' '$3=="ABSENT"' "$OUT/results.tsv" | wc -l)
jlog "journey end fails=$fails absent=$absent summary=$OUT/SUMMARY.md"
sync
echo "summary: $OUT/SUMMARY.md"
[[ "$fails" -eq 0 ]] || exit 1
if [[ "$absent" -gt 0 ]]; then
  echo "incomplete: $absent row(s) were not run because a prerequisite is missing, see the ABSENT rows" >&2
  exit 3
fi
