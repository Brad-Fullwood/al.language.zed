#!/usr/bin/env bash
# Runs INSIDE the container. Drives the SAME AL file through Zed (this repo's
# extension) and VS Code (Microsoft's AL extension) in sequence, then stitches
# the two screenshots into one side-by-side comparison PNG with ImageMagick.
# Exits non-zero when a runner failed, also when there is a picture.
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUTD=${OUTD:-/out}
mkdir -p "$OUTD"
rm -f "$OUTD"/{zed,vscode,compare}.png

echo "######################## ZED ########################"
OUT="$OUTD/zed.png" "$HERE/run-zed.sh"; zed_rc=$?

echo "###################### VS CODE ######################"
OUT="$OUTD/vscode.png" "$HERE/run-vscode.sh"; vscode_rc=$?

echo "###################### STITCH #######################"
rc=1
if [[ -f "$OUTD/zed.png" && -f "$OUTD/vscode.png" ]]; then
  montage -font /usr/share/fonts/truetype/dejavu/DejaVuSans.ttf \
    -background '#1b1b1b' -fill white -pointsize 20 \
    -label 'Zed  +  this repo'\''s AL extension'     "$OUTD/zed.png" \
    -label 'VS Code  +  ms-dynamics-smb.al'          "$OUTD/vscode.png" \
    -tile 2x1 -geometry +6+6 "$OUTD/compare.png" && rc=0
  [[ $rc -eq 0 ]] && echo "COMPARE: $OUTD/compare.png ($(stat -c%s "$OUTD/compare.png") bytes)"
else
  echo "STITCH SKIPPED, missing $( [[ -f "$OUTD/zed.png" ]] || echo zed.png ) $( [[ -f "$OUTD/vscode.png" ]] || echo vscode.png )"
fi
echo "CHILD_EXIT: zed $zed_rc, vscode $vscode_rc"
[[ $zed_rc -eq 0 && $vscode_rc -eq 0 && $rc -eq 0 ]]
