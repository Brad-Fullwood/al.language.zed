#!/usr/bin/env bash
# Sourced by run-zed.sh and run-vscode.sh INSIDE the container: the project copy,
# the frame and what the editor showed when it was taken.
#
# A runner writes three files next to each other for drive.sh to judge:
#   zed.png    the frame
#   zed.txt    the text in the frame, read with tesseract
#   zed.state  active_file=  path (VS Code) or name (Zed) of the active tab
#              packages=     number and hash of the symbol packages in the project copy
#              symbols=      `loaded`, or what is missing

# The project at /tmp/proj, with the packages of /symbols when they are mounted.
copy_project() {
  rm -rf /tmp/proj; cp -R "${EXT_PROJ:-$REPO/$PROJ_SUBDIR}" /tmp/proj
  if [ -d /symbols ]; then
    mkdir -p /tmp/proj/.alpackages && cp /symbols/*.app /tmp/proj/.alpackages/ || exit 2
  fi
  [ -f "/tmp/proj/$OPEN_FILE" ] || { echo "OPEN_FILE not found: $OPEN_FILE"; exit 2; }
}

package_count() { find /tmp/proj/.alpackages -name '*.app' 2>/dev/null | wc -l; }

packages_id() {
  [ "$(package_count)" -gt 0 ] || { echo "0 none"; return; }
  echo "$(package_count) $(cd /tmp/proj/.alpackages 2>/dev/null && sha256sum -- *.app 2>/dev/null | sha256sum | cut -c1-16)"
}

# A slow first paint and a slow language server look alike to pgrep. Only the
# visible trust dialog needs Enter. Retrying it in the editor changes line 1.
wait_for_zed_lsp() {
  local started=$SECONDS attempts=0 labels
  while (( SECONDS - started < 35 )); do
    pgrep -f '/al-lsp --stdio' >/dev/null && return 0
    if (( attempts < 3 )); then
      if labels=$(grim - 2>/dev/null | tesseract stdin stdout --psm 11 2>/dev/null) &&
         [[ "$labels" == *"Restricted Mode"* && "$labels" == *"Trust and Continue"* ]]; then
        pgrep -f '/al-lsp --stdio' >/dev/null && return 0
        # The first virtual keyboard can appear before Zed has focus.
        # Recheck the actual prompt after allowing a new frame to paint.
        wtype -s 200 -k Return || return 1
        (( attempts += 1 ))
        sleep 3
        continue
      fi
    fi
    sleep 1
  done
  echo "FAIL: Zed did not start al-lsp (visible trust prompt attempts: $attempts)"
  return 1
}

# take_frame PNG
take_frame() {
  local attempt visible
  rm -f "$1" "${1%.png}.txt"
  # The editor can signal readiness before its compositor has presented
  # a frame. Even a solid black PNG is a valid non-empty file to grim.
  for attempt in 1 2 3 4; do
    if grim "$1" 2>&1 && [ -s "$1" ]; then
      visible=$(convert "$1" -colorspace Gray -format '%[fx:standard_deviation>0.01]' info:)
      [[ "$visible" == 1 ]] && break
    fi
    if [[ $attempt == 4 ]]; then echo "FAIL: blank or missing editor frame $1"; return 1; fi
    sleep 1
  done
  echo "SHOT: $1 ($(stat -c%s "$1") bytes)"
  # Editor text is about 14 px high, tesseract reads it at three times the size.
  convert "$1" -resize 300% /tmp/frame-text.png &&
    tesseract /tmp/frame-text.png - --psm 11 > "${1%.png}.txt"
  rm -f /tmp/frame-text.png
  return 0
}

# write_state PNG ACTIVE_FILE SYMBOLS
write_state() {
  printf 'active_file=%s\npackages=%s\nsymbols=%s\n' "$2" "$(packages_id)" "$3" > "${1%.png}.state"
  echo "STATE: $(tr '\n' ' ' < "${1%.png}.state")"
}

# Cage exits when its client exits. SIGTERM to Cage itself can abort
# libwayland on the headless backend, hiding a real failure after the frame.
# Keep the client alive even when a launcher hands off to another process.
start_cage() {
  CAGE_STOP="$XDG_RUNTIME_DIR/cage-stop-$$"
  mkfifo "$CAGE_STOP" || return 1
  # Keep a reader open so a fast stop cannot lose its signal.
  exec {CAGE_CONTROL}<>"$CAGE_STOP" || return 1
  # The child shell receives both the stop pipe and the full argv.
  # shellcheck disable=SC2016
  cage -- bash -c '
    pipe=$1; shift
    "$@" &
    read -r -t 600 <>"$pipe" || exit 1
    kill %1 2>/dev/null || :
  ' _ "$CAGE_STOP" "$@" &
  CAGE_PID=$!
}

# Wait for this compositor before the next editor starts. A screenshot by
# itself cannot establish that the run exited cleanly.
stop_cage() {
  printf 'stop\n' >&"$CAGE_CONTROL"
  for _ in {1..50}; do
    if ! kill -0 "$CAGE_PID" 2>/dev/null; then
      exec {CAGE_CONTROL}>&-
      rm -f "$CAGE_STOP"
      wait "$CAGE_PID"
      return $?
    fi
    sleep 0.2
  done
  echo "Timed out stopping Cage" >&2
  kill -KILL "$CAGE_PID" 2>/dev/null || :
  wait "$CAGE_PID" 2>/dev/null || :
  exec {CAGE_CONTROL}>&-
  rm -f "$CAGE_STOP"
  return 1
}
