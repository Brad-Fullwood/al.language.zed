# Shared helpers for journey.sh and its stage files. Sourced, not executed.
#
# Set by journey.sh before sourcing the stages:
#   ROOT        repo root
#   OUT         output directory (absolute), one subfolder per stage
#   PROJ        scratch AL project created by stage 1 (absolute)
#   TARGET_DIR  cargo target dir holding debug/al-lsp and debug/al-explorer
#   ALX         $TARGET_DIR/debug/al-explorer
#   ALLSP       $TARGET_DIR/debug/al-lsp
#   ALC_DLL     Microsoft alc.dll used for the reference build, empty when there is none
#   HAVE_BRIDGE 1 when the al-lsp build has the semantic bridge beside it

CDX_TENANT=1b7a9471-d313-4aa4-99e8-7a6c762c8e7d
CDX_ENV=Sandbox
CDX_COMPANY="CRONUS UK Ltd."
SLOW_SECONDS=5

# record STAGE ITEM STATUS NOTE
# Appends to $OUT/results.tsv and prints one line. STATUS is one of
#   PASS      the output or file was checked and holds what it must
#   ANSWERED  the command ended as documented, nothing checked what it printed
#   REFUSED   the command said no and the documentation says it does
#   FAIL      none of the above
#   NIGGLE    it worked and something about it is worth a look
#   SKIP      not run on purpose
#   ABSENT    not run because this machine lacks a prerequisite
#   SHOT      only a screenshot at the path in NOTE proves it, a later reader judges it
record() {
  local stage="$1" item="$2" status="$3" note="${4:-}"
  printf '%s\t%s\t%s\t%s\n' "$stage" "$item" "$status" "$note" >> "$OUT/results.tsv"
  printf '%-6s %s.%s %s\n' "$status" "$stage" "$item" "$note"
}

# run_step STAGE ITEM TIMEOUT_SECONDS CMD...
# Runs CMD with stdout and stderr captured to $OUT/STAGE/ITEM.log, writes the exit
# code to ITEM.rc and the wall time to ITEM.secs. Returns the command's exit code.
# Records a NIGGLE when the step takes longer than $SLOW_SECONDS. The caller records
# PASS or FAIL after checking the output.
run_step() {
  local stage="$1" item="$2" limit="$3"; shift 3
  mkdir -p "$OUT/$stage"
  local log="$OUT/$stage/$item.log" start end rc
  printf '$ %q ' "$@" > "$log"; printf '\n' >> "$log"
  start=$(date +%s.%N)
  timeout "$limit" "$@" >> "$log" 2>&1; rc=$?
  end=$(date +%s.%N)
  echo "$rc" > "$OUT/$stage/$item.rc"
  local secs; secs=$(awk -v a="$start" -v b="$end" 'BEGIN{printf "%.1f", b-a}')
  echo "$secs" > "$OUT/$stage/$item.secs"
  if awk -v s="$secs" -v l="$SLOW_SECONDS" 'BEGIN{exit !(s>l)}'; then
    record "$stage" "$item.time" NIGGLE "took ${secs}s (over ${SLOW_SECONDS}s)"
  fi
  return "$rc"
}

# step_log STAGE ITEM -> path of the captured log
step_log() { echo "$OUT/$1/$2.log"; }
# step_body LOG: the step's output without the command line run_step writes first and without the
# tenant notice a connecting command prints before its answer ("tenant CDX (<guid>) demo").
step_body() { tail -n +2 "$1" | grep -Ev '^tenant .* \([0-9a-f-]{36}\) [a-z]+$'; }

# check_cdx_launch FILE: fails unless every tenant in the launch.json is the CDX tenant.
check_cdx_launch() {
  local f="$1"
  [[ -f "$f" ]] || { echo "no launch.json at $f"; return 1; }
  local tenants
  tenants=$(grep -o '"tenant"[[:space:]]*:[[:space:]]*"[^"]*"' "$f" | sed 's/.*"\([^"]*\)"$/\1/' | sort -u)
  [[ "$tenants" == "$CDX_TENANT" ]] || { echo "launch.json tenant is '$tenants', expected $CDX_TENANT"; return 1; }
}

# cdx_token: exports BC_ACCESS_TOKEN, which al-bc reads, for the CDX tenant. Without the variable the shell
# command in JOURNEY_TOKEN_COMMAND prints the token. It stays in the environment, never in a file or log.
# Returns 1 when there is no token.
cdx_token() {
  [[ -n "${BC_ACCESS_TOKEN:-}" ]] && return 0
  [[ -n "${JOURNEY_TOKEN_COMMAND:-}" ]] || return 1
  BC_ACCESS_TOKEN=$(JOURNEY_TENANT="$CDX_TENANT" bash -c "$JOURNEY_TOKEN_COMMAND" 2>/dev/null) || return 1
  [[ -n "$BC_ACCESS_TOKEN" ]] || return 1
  export BC_ACCESS_TOKEN
}

# A folder the journey may clear carries this file, which names its use, the user and the checkout.
JOURNEY_MARKER=.al-journey
journey_marker() { printf 'al-journey %s, user %s, checkout %s\n' "$1" "$(id -u)" "$ROOT"; }

# journey_owns DIR USE: DIR is a real folder of this user and its marker names this use and checkout.
journey_owns() {
  local dir="$1" marker="$1/$JOURNEY_MARKER"
  [[ -d "$dir" && ! -L "$dir" && -O "$dir" && -f "$marker" && ! -L "$marker" ]] \
    && [[ "$(cat "$marker")" == "$(journey_marker "$2")" ]]
}

# journey_claim_dir DIR USE: makes DIR, or takes it when it is empty or already the journey's. Anything else
# is refused and left as it is.
journey_claim_dir() {
  local dir="${1%/}"
  journey_owns "$dir" "$2" && return 0
  if [[ ! -e "$dir" && ! -L "$dir" ]]; then
    mkdir -p "$(dirname "$dir")" && mkdir -m 700 "$dir" || return 1
  elif [[ -L "$dir" || ! -d "$dir" || ! -O "$dir" || -n "$(ls -A "$dir")" ]]; then
    echo "journey: $dir was not made by this checkout's journey, so it is left alone. Choose another folder." >&2
    return 1
  fi
  journey_marker "$2" > "$dir/$JOURNEY_MARKER"
}

# journey_clear_dir DIR USE: empties a folder that journey_claim_dir made. Refuses any other.
journey_clear_dir() {
  journey_claim_dir "$1" "$2" && rm -rf -- "${1%/}" && journey_claim_dir "$1" "$2"
}

# journey_cache_dir: the folder under JOURNEY_DATA_HOME that belongs to this user and checkout.
journey_cache_dir() {
  local parent="${JOURNEY_DATA_HOME:-${XDG_CACHE_HOME:-$HOME/.cache}/al-journey}" checkout
  checkout=$(printf '%s' "$ROOT" | sha256sum)
  printf '%s/source-index-%s-%s\n' "${parent%/}" "$(id -u)" "${checkout:0:12}"
}

# journey_find_alc: sets ALC_DLL to the alc.dll to build with: JOURNEY_ALC, else the one al-explorer finds
# (AL_TOOL_PATH, then the dotnet tool stores). Its doctor needs a project, so it gets an empty one.
journey_find_alc() {
  local probe="$OUT/00/toolchain" answer="$OUT/00/doctor.json"
  ALC_DLL="${JOURNEY_ALC:-}"
  if [[ -z "$ALC_DLL" ]]; then
    mkdir -p "$probe"
    printf '%s\n' '{"id":"5d0b5a0e-6f0e-4a0a-9d55-3c2f1f7f7a10","name":"Journey Toolchain","publisher":"Journey Test","version":"1.0.0.0","runtime":"17.0"}' > "$probe/app.json"
    env -C "$probe" "$ALX" doctor --json > "$answer" 2> "$OUT/00/doctor.err"
    env -C "$probe" "$ALX" daemon-shutdown > /dev/null 2>&1
    if ! jq -e '.project' "$answer" > /dev/null 2>&1; then
      record 00 prereq.alc FAIL "al-explorer doctor gave no report: $(cat "$OUT/00/doctor.err" "$answer" | tr '\n' ' ' | cut -c1-200)"
      return
    fi
    ALC_DLL=$(jq -r '.toolchain.alc // empty' "$answer")
  fi
  if [[ -f "$ALC_DLL" ]]; then
    record 00 prereq.alc PASS "$ALC_DLL"
  else
    record 00 prereq.alc ABSENT "no Microsoft compiler${ALC_DLL:+ at $ALC_DLL}: set JOURNEY_ALC to an alc.dll, set AL_TOOL_PATH, or run al-explorer setup"
    ALC_DLL=""
  fi
}

# journey_no_alc: says why the Microsoft compiler cannot build $PROJ. Fails when it can.
journey_no_alc() {
  if [[ -z "${ALC_DLL:-}" ]]; then echo "no Microsoft compiler, see 00.prereq.alc"
  elif ! compgen -G "$PROJ/.alpackages/*.app" > /dev/null; then echo "no symbol packages in .alpackages: run stage 2, or set JOURNEY_SYMBOLS with --offline"
  else return 1; fi
}

# journey_prerequisites: one row per thing the stages need from the machine. Sets ALC_DLL.
journey_prerequisites() {
  local tool
  mkdir -p "$OUT/00"
  for tool in jq envsubst python3 unzip xmllint dotnet podman; do
    # Only stages 3 and 4 start the container.
    [[ "$tool" == podman && ",$STAGES," != *,3,* && ",$STAGES," != *,4,* ]] && continue
    if command -v "$tool" > /dev/null; then
      record 00 "prereq.$tool" PASS "$(command -v "$tool")"
    else
      record 00 "prereq.$tool" ABSENT "$tool is not on PATH"
    fi
  done
  journey_find_alc
  if [[ "$HAVE_BRIDGE" == 1 ]]; then
    record 00 prereq.bridge PASS "semantic bridge beside $ALLSP"
  else
    record 00 prereq.bridge ABSENT "al-lsp has no semantic bridge: build al-lsp with --features semantic"
  fi
}
