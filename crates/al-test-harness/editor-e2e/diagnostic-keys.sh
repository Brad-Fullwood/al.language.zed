#!/usr/bin/env bash
# Run inside the disposable Zed compositor on Pricing.Codeunit.al.
set -euo pipefail
# shellcheck source=crates/al-test-harness/editor-e2e/container/frame.sh
source /opt/al/frame.sh
export OMP_THREAD_LIMIT=1 MAGICK_THREAD_LIMIT=1
file=/tmp/proj/src/Pricing.Codeunit.al
log="$HOME/.local/share/al-lsp/logs/al-lsp.log"
initial=/out/artifact-pricing-initial.al
test -s /tmp/control.app
test -s "$log"
cp "$file" "$initial"
trap 'cp "$file" /out/artifact-pricing-final.al; cp "$log" /out/artifact-diagnostic.log' EXIT

event() { echo "$(date +%s%3N) $*" | tee -a /out/artifact-events.txt; }

# Wait for analysis before opening the panel. Each transition changes
# the count, so a previous report cannot satisfy the next check.
check_panel() {
    local stage=$1 count=$2 limit=$3 last="" frame="/out/shot-$1-panel.png"
    local text="/out/artifact-$1-panel.txt" i attempt
    for ((i=0; i<limit; ++i)); do
        last=$(grep -F 'project semantic analysis complete' "$log" | tail -1 || true)
        [[ $last == *" findings=$count "* ]] && break
        sleep .1
    done
    if [[ $last != *" findings=$count "* ]]; then
        echo "FAIL $stage expected $count findings, last analysis: $last" >&2
        return 1
    fi
    event "$stage $last"
    cmp "$initial" "$file"
    wtype -M ctrl -M shift -k m -m shift -m ctrl
    for attempt in 1 2 3 4; do
        sleep .5
        take_frame "$frame"
        mv "${frame%.png}.txt" "$text"
        if ((count == 0)); then
            if grep -Fiq "No problems in workspace" "$text"; then break; fi
        # Require both error headings. The project tree also lists the files.
        elif grep -Eiq 'Invoice.*Codeunit.*src/' "$text" &&
             grep -Eiq 'Quote.*Codeunit.*src/' "$text" &&
             [[ $(grep -Ec 'GetAmount.*al-analyzer AL[0O]132' "$text") == 2 ]]; then
            break
        fi
        if ((attempt == 4)); then
            echo "FAIL $stage unexpected problems panel in $frame" >&2
            return 1
        fi
    done
    wtype -M ctrl -k w -m ctrl
    sleep .5
}

check_panel initial 0 900
line=$(grep -Fnx '    procedure GetAmount(): Integer' "$file" | cut -d: -f1)
steps=()
back=()
suffix='(): Integer'
for ((i=1; i<line; ++i)); do steps+=(-k Down); done
for ((i=0; i<${#suffix}; ++i)); do back+=(-k Left); done
wtype -k Escape -M ctrl -k Home -m ctrl
sleep .25
wtype "${steps[@]}" -k End "${back[@]}"
sleep .3
wtype -d 50 'Draft'
event typed
sleep .3
grim /out/shot-editing.png
check_panel broken 2 120
event undo
wtype -M ctrl -k z -m ctrl
sleep .3
grim /out/shot-undo.png
check_panel repaired 0 120
cmp "$initial" "$file"
echo 'DIAGNOSTICS: PASS (two unopened callers, unsaved rename and undo)'
