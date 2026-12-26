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

# The compositor is gone before the next editor starts, so no frame shows the wrong one.
stop_cage() {
  kill "$1" 2>/dev/null
  for _ in {1..20}; do kill -0 "$1" 2>/dev/null || return 0; sleep 0.5; done
  kill -9 "$1" 2>/dev/null
}
