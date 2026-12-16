#!/usr/bin/env bash
# Run after trust in the disposable container, on CustomerProbe.Codeunit.al.
set -eu
log="$HOME/.local/share/al-lsp/logs/al-lsp.log"
for _ in {1..180}; do
  grep -q 'project semantic analysis complete' "$log" && break
  sleep 1
done
grep -E 'Staged symbol packages|Semantic bridge initialized|project semantic analysis complete' "$log" > /out/artifact-toolchain.log
wtype -M ctrl -k g -m ctrl
sleep 1
wtype '5:35'
sleep 1
wtype -k Return
sleep 2
wtype -M ctrl -k k -m ctrl
sleep 0.5
wtype -M ctrl -k i -m ctrl
sleep 3
grim /out/shot-customer.png
wtype -k Escape
sleep 1
wtype -M ctrl -M shift -k m -m shift -m ctrl
sleep 3
grim /out/shot-diagnostics.png

# Check the two frames independently. An editor window alone proves neither path.
tesseract /out/shot-customer.png /tmp/customer --psm 11
tesseract /out/shot-diagnostics.png /tmp/diagnostics --psm 11
grep -Fq 'Base Application package' /tmp/customer.txt
grep -Eq 'Table +18' /tmp/customer.txt
grep -Eq 'MissingEditorMethod.*al-analyzer AL[0O]132' /tmp/diagnostics.txt
grep -Fq 'Semantic bridge initialized' /out/artifact-toolchain.log
grep -Fq 'project semantic analysis complete' /out/artifact-toolchain.log
grep -Fq '(8,24): error AL0132:' /out/artifact-compiler.txt
echo 'TOOLCHAIN: PASS (Customer table 18, MissingEditorMethod AL0132)'
