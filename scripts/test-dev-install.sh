#!/usr/bin/env bash
# Tests the `make install` route against stub binaries. Every path lives under
# one temporary directory, which is removed on exit.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT

target_dir=$t/target
install_dir=$t/bin
work_dir=$t/work
ext_dir=$t/ext
home_dir=$t/home
xdg_dir=$t/xdg
repro_dir=$t/repro

for p in "$target_dir" "$install_dir" "$work_dir" "$ext_dir" "$home_dir" "$xdg_dir" "$repro_dir"; do
  case "$p" in
    "$t"/?*) ;;
    *) echo "test-dev-install: $p is not under $t" >&2; exit 1 ;;
  esac
done

failures=0
pass() { echo "ok - $1"; }
fail() { echo "not ok - $1: $2"; failures=$((failures + 1)); }

# Runs make in directory $1 with every path under $t. $2 is -s or -n.
run_make() {
  local dir=$1 flag=$2
  shift 2
  env -u XDG_DATA_HOME -u CARGO_TARGET_DIR HOME="$home_dir" \
    make "$flag" -C "$dir" \
    TARGET_DIR="$target_dir" INSTALL_DIR="$install_dir" \
    ZED_WORK_DIR="$work_dir" ZED_EXT_DIR="$ext_dir" "$@"
}

stub() {
  printf '#!/bin/sh\n%s\n' "$2" > "$1"
  chmod 755 "$1"
}

reset_tree() {
  rm -rf "$target_dir" "$install_dir" "$work_dir" "$ext_dir" "$home_dir"
  mkdir -p "$target_dir/editor/build/al-semantic-x/out/bridge" "$home_dir"
  stub "$target_dir/editor/al-lsp" 'echo "al-lsp 0.5.0 (test)"'
  stub "$target_dir/editor/al-explorer" 'echo "al-explorer test"'
  echo "bridge" > "$target_dir/editor/build/al-semantic-x/out/bridge/AlBridge.dll"
}

# Names and checksums of everything under the work dir. Empty when it is absent.
snapshot_work() {
  { find "$work_dir" -print; find "$work_dir" -type f -exec cksum {} +; } 2>/dev/null | sort || true
}

# Fresh install.
reset_tree
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
if [ "$rc" -eq 0 ] \
  && [ -x "$work_dir/dev/al-lsp" ] && [ -x "$work_dir/dev/al-explorer" ] \
  && [ -f "$work_dir/dev/bridge/AlBridge.dll" ] \
  && [ "$(cat "$work_dir/dev/BUILD")" = "al-lsp 0.5.0 (test)" ] \
  && cmp -s "$install_dir/al" "$install_dir/al-explorer" \
  && [ ! -e "$install_dir/.al-install.tmp" ] && [ ! -e "$work_dir/dev/.al-install.tmp" ]; then
  pass "fresh install"
else
  fail "fresh install" "exit $rc: $out"
fi

# A staged al-lsp that does not answer --version leaves the old copy in place.
reset_tree
# shellcheck disable=SC2016 # $1 expands inside the stub, not here
stub "$target_dir/editor/al-lsp" 'if [ "$1" = --version ]; then exit 1; fi; echo "al-lsp 0.5.0 (test)"'
mkdir -p "$work_dir/dev"
printf 'old' > "$work_dir/dev/al-lsp"
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
if [ "$rc" -ne 0 ] && [ "$(cat "$work_dir/dev/al-lsp")" = old ] && grep -q 'does not run' <<<"$out"; then
  pass "staged al-lsp does not run, old copy kept"
else
  fail "staged al-lsp does not run, old copy kept" "exit $rc: $out"
fi

# Missing al-explorer stops before anything under the work dir changes.
reset_tree
mkdir -p "$work_dir/dev"
printf 'old' > "$work_dir/dev/al-lsp"
rm -f "$target_dir/editor/al-explorer"
before=$(snapshot_work)
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
after=$(snapshot_work)
if [ "$rc" -ne 0 ] && grep -q "missing, run 'make install-build' first" <<<"$out" \
  && [ -n "$before" ] && [ "$before" = "$after" ]; then
  pass "missing al-explorer, work dir unchanged"
else
  fail "missing al-explorer, work dir unchanged" "exit $rc: $out"
fi

# No bridge build stops before anything changes, so an old bridge/ is not kept
# beside a new al-lsp.
reset_tree
mkdir -p "$work_dir/dev/bridge"
printf 'old' > "$work_dir/dev/al-lsp"
printf 'old bridge' > "$work_dir/dev/bridge/AlBridge.dll"
rm -r "$target_dir/editor/build/al-semantic-x"
before=$(snapshot_work)
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
after=$(snapshot_work)
if [ "$rc" -ne 0 ] && grep -q "no semantic bridge under" <<<"$out" \
  && [ -n "$before" ] && [ "$before" = "$after" ] && [ ! -e "$install_dir/al-lsp" ]; then
  pass "missing bridge build, nothing installed"
else
  fail "missing bridge build, nothing installed" "exit $rc: $out"
fi

# The build folder layout of newer cargo, build/al-semantic/<hash>/out, with no
# build messages: the bridge is found and installed.
reset_tree
rm -rf "$target_dir/editor/build/al-semantic-x"
mkdir -p "$target_dir/editor/build/al-semantic/0123abcd/out/bridge"
echo "bridge new layout" > "$target_dir/editor/build/al-semantic/0123abcd/out/bridge/AlBridge.dll"
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
if [ "$rc" -eq 0 ] && [ "$(cat "$work_dir/dev/bridge/AlBridge.dll")" = "bridge new layout" ] \
  && [ "$(cat "$install_dir/bridge/AlBridge.dll")" = "bridge new layout" ]; then
  pass "bridge under build/al-semantic/<hash>/out is installed"
else
  fail "bridge under build/al-semantic/<hash>/out is installed" "exit $rc: $out"
fi

# Two bridge builds: the one the al-lsp build messages name is installed, even
# when the other directory is newer.
reset_tree
mkdir -p "$target_dir/editor/build/al-semantic-y/out/bridge"
echo "other bridge" > "$target_dir/editor/build/al-semantic-y/out/bridge/AlBridge.dll"
touch -t 203001010000 "$target_dir/editor/build/al-semantic-y/out/bridge"
printf '%s\n' \
  '{"reason":"compiler-artifact","package_id":"path+file:///src/al/crates/al-semantic#0.5.0"}' \
  "{\"reason\":\"build-script-executed\",\"package_id\":\"path+file:///src/al/crates/al-syntax#0.5.0\",\"env\":[],\"out_dir\":\"$target_dir/editor/build/al-semantic-y/out\"}" \
  "{\"reason\":\"build-script-executed\",\"package_id\":\"path+file:///src/al/crates/al-semantic#0.5.0\",\"linked_libs\":[],\"env\":[],\"out_dir\":\"$target_dir/editor/build/al-semantic-x/out\"}" \
  > "$target_dir/editor/al-lsp-build-messages.json"
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
if [ "$rc" -eq 0 ] && [ "$(cat "$work_dir/dev/bridge/AlBridge.dll")" = bridge ] \
  && [ "$(cat "$install_dir/bridge/AlBridge.dll")" = bridge ]; then
  pass "two bridge builds, the one the build messages name is installed"
else
  fail "two bridge builds, the one the build messages name is installed" "exit $rc: $out"
fi

# Two bridge builds and no build messages: stop, nothing installed.
reset_tree
mkdir -p "$target_dir/editor/build/al-semantic-y/out/bridge"
echo "other bridge" > "$target_dir/editor/build/al-semantic-y/out/bridge/AlBridge.dll"
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
if [ "$rc" -ne 0 ] && grep -q "2 semantic bridge builds under" <<<"$out" \
  && [ ! -e "$work_dir/dev/al-lsp" ] && [ ! -e "$install_dir/al-lsp" ]; then
  pass "two bridge builds and no build messages, nothing installed"
else
  fail "two bridge builds and no build messages, nothing installed" "exit $rc: $out"
fi

# Build messages name executables outside the target dir. Those are installed,
# not the stale copies under the target dir.
reset_tree
mkdir -p "$t/elsewhere"
stub "$target_dir/editor/al-lsp" 'echo "al-lsp 0.4.0 (stale)"'
stub "$target_dir/editor/al-explorer" 'echo "al-explorer stale"'
stub "$t/elsewhere/al-lsp" 'echo "al-lsp 0.5.0 (test)"'
stub "$t/elsewhere/al-explorer" 'echo "al-explorer test"'
printf '%s\n' \
  "{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///src/al/crates/al-lsp#0.5.0\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"al-lsp\"},\"executable\":\"$t/elsewhere/al-lsp\"}" \
  > "$target_dir/editor/al-lsp-build-messages.json"
printf '%s\n' \
  "{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///src/al/crates/al-explorer#0.5.0\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"al-explorer\"},\"executable\":\"$t/elsewhere/al-explorer\"}" \
  > "$target_dir/editor/al-explorer-build-messages.json"
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
if [ "$rc" -eq 0 ] && [ "$(cat "$work_dir/dev/BUILD")" = "al-lsp 0.5.0 (test)" ] \
  && cmp -s "$work_dir/dev/al-lsp" "$t/elsewhere/al-lsp" \
  && cmp -s "$work_dir/dev/al-explorer" "$t/elsewhere/al-explorer"; then
  pass "build messages name executables outside the target dir, those are installed"
else
  fail "build messages name executables outside the target dir, those are installed" "exit $rc: $out"
fi

# A cargo target triple moves the output into <triple>/editor. The messages name
# that build, and it is installed. The Makefile does not read CARGO_BUILD_TARGET,
# so this case feeds the messages such a build writes.
reset_tree
triple="$target_dir/x86_64-unknown-linux-gnu/editor"
mkdir -p "$triple/build/al-semantic-z/out/bridge"
echo "bridge triple" > "$triple/build/al-semantic-z/out/bridge/AlBridge.dll"
stub "$triple/al-lsp" 'echo "al-lsp 0.5.0 (test)"'
stub "$triple/al-explorer" 'echo "al-explorer test"'
stub "$target_dir/editor/al-lsp" 'echo "al-lsp 0.4.0 (stale)"'
stub "$target_dir/editor/al-explorer" 'echo "al-explorer stale"'
printf '%s\n' \
  "{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///src/al/crates/al-lsp#0.5.0\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"al-lsp\"},\"executable\":\"$triple/al-lsp\"}" \
  "{\"reason\":\"build-script-executed\",\"package_id\":\"path+file:///src/al/crates/al-semantic#0.5.0\",\"linked_libs\":[],\"env\":[],\"out_dir\":\"$triple/build/al-semantic-z/out\"}" \
  > "$target_dir/editor/al-lsp-build-messages.json"
printf '%s\n' \
  "{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///src/al/crates/al-explorer#0.5.0\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"al-explorer\"},\"executable\":\"$triple/al-explorer\"}" \
  > "$target_dir/editor/al-explorer-build-messages.json"
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
if [ "$rc" -eq 0 ] && [ "$(cat "$work_dir/dev/BUILD")" = "al-lsp 0.5.0 (test)" ] \
  && [ "$(cat "$work_dir/dev/bridge/AlBridge.dll")" = "bridge triple" ] \
  && cmp -s "$work_dir/dev/al-lsp" "$triple/al-lsp" \
  && cmp -s "$work_dir/dev/al-explorer" "$triple/al-explorer"; then
  pass "CARGO_BUILD_TARGET set, the triple directory build is installed"
else
  fail "CARGO_BUILD_TARGET set, the triple directory build is installed" "exit $rc: $out"
fi

# The build messages name an executable that is not there: nothing is installed.
reset_tree
mkdir -p "$work_dir/dev"
printf 'old' > "$work_dir/dev/al-lsp"
printf '%s\n' \
  "{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///src/al/crates/al-lsp#0.5.0\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"al-lsp\"},\"executable\":\"$t/gone/al-lsp\"}" \
  > "$target_dir/editor/al-lsp-build-messages.json"
before=$(snapshot_work)
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
after=$(snapshot_work)
if [ "$rc" -ne 0 ] && grep -qF "missing, run 'make install-build' first" <<<"$out" \
  && [ -n "$before" ] && [ "$before" = "$after" ] && [ ! -e "$install_dir/al-lsp" ]; then
  pass "build messages name a missing executable, nothing installed"
else
  fail "build messages name a missing executable, nothing installed" "exit $rc: $out"
fi

# install-status names the clone the dev extension link points at.
reset_tree
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
status=$(run_make "$repo" -s install-status 2>&1) || rc=$?
if [ "$rc" -eq 0 ] && grep -qxF "dev ext link: $repo" <<<"$status"; then
  pass "install-status: link to this clone"
else
  fail "install-status: link to this clone" "exit $rc: $out $status"
fi
mkdir -p "$t/other-clone"
ln -sfn "$t/other-clone" "$ext_dir/al"
rc=0
status=$(run_make "$repo" -s install-status 2>&1) || rc=$?
if [ "$rc" -eq 0 ] && grep -qF "dev ext link: $t/other-clone, points at another clone, not $repo" <<<"$status"; then
  pass "install-status: link to another clone"
else
  fail "install-status: link to another clone" "exit $rc: $status"
fi

# Zed compares the installed directory's mtime with its index at startup.
# Editing the target of an existing dev link leaves that directory unchanged.
check_dev_rescan() {
  local clone=$1 expected=$2 rc=0 out
  reset_tree
  mkdir -p "$ext_dir"
  ln -s "$clone" "$ext_dir/al"
  printf 'sentinel' > "$t/index.json"
  touch -t 200101010000 "$ext_dir"
  touch -t 200201010000 "$t/index.json"
  out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
  local refreshed=no
  if [ "$ext_dir" -nt "$t/index.json" ]; then refreshed=yes; fi
  if [ "$rc" -eq 0 ] && [ "$refreshed" = "$expected" ] \
      && [ "$(readlink "$ext_dir/al")" = "$clone" ] && [ "$(cat "$t/index.json")" = sentinel ]; then
    pass "install-files: request Zed rescan for $clone ($expected)"
  else
    fail "install-files: Zed rescan for $clone" "expected $expected, got $refreshed, exit $rc: $out"
  fi
}
check_dev_rescan "$repo" yes
check_dev_rescan "$t/other-clone" no

# The dev link is a symlink to this clone under another path. Both sides are
# compared as canonical paths, so the status names this clone.
reset_tree
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
mkdir -p "$t/links"
ln -sfn "$repo" "$t/links/clone"
ln -sfn "$t/links/clone" "$ext_dir/al"
status=$(run_make "$repo" -s install-status 2>&1) || rc=$?
if [ "$rc" -eq 0 ] && grep -qxF "dev ext link: $t/links/clone" <<<"$status"; then
  pass "install-status: clone reached through a symlink"
else
  fail "install-status: clone reached through a symlink" "exit $rc: $out $status"
fi

# A relative dev link resolves from the folder that holds it, not from make's
# working directory.
rc=0
ln -sfn ../links/clone "$ext_dir/al"
status=$(run_make "$repo" -s install-status 2>&1) || rc=$?
if [ "$rc" -eq 0 ] && grep -qxF "dev ext link: ../links/clone" <<<"$status"; then
  pass "install-status: relative link to this clone"
else
  fail "install-status: relative link to this clone" "exit $rc: $status"
fi

# An alias that is not ours is left alone.
reset_tree
mkdir -p "$install_dir"
printf 'not ours\n' > "$install_dir/al"
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
if [ "$rc" -eq 0 ] && grep -q 'is not our alias' <<<"$out" && [ "$(cat "$install_dir/al")" = "not ours" ]; then
  pass "foreign alias left untouched"
else
  fail "foreign alias left untouched" "exit $rc: $out"
fi

# Names and checksums of everything under the install dir and the work dir.
snapshot_all() {
  { find "$install_dir" "$work_dir" -print; find "$install_dir" "$work_dir" -type f -exec cksum {} +; } 2>/dev/null | sort || true
}

# A `bridge` folder in the bin directory that is not ours stops the install
# before anything is copied, and its content stays.
reset_tree
mkdir -p "$install_dir/bridge/deep"
printf 'keep me\n' > "$install_dir/bridge/deep/sentinel.txt"
printf 'old lsp\n' > "$install_dir/al-lsp"
before=$(snapshot_all)
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
after=$(snapshot_all)
if [ "$rc" -ne 0 ] && grep -q "is not the bridge folder of an earlier" <<<"$out" \
  && grep -qF "$install_dir/bridge" <<<"$out" \
  && [ "$(cat "$install_dir/bridge/deep/sentinel.txt")" = "keep me" ] \
  && [ -n "$before" ] && [ "$before" = "$after" ] && [ ! -e "$work_dir/dev/al-lsp" ]; then
  pass "foreign bridge folder in the bin directory, nothing installed"
else
  fail "foreign bridge folder in the bin directory, nothing installed" "exit $rc: $out"
fi

# The same for a `bridge` that is a link: the folder it points at stays.
reset_tree
mkdir -p "$install_dir" "$t/elsewhere"
printf 'keep me\n' > "$t/elsewhere/AlBridge.dll"
ln -s "$t/elsewhere" "$install_dir/bridge"
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
if [ "$rc" -ne 0 ] && grep -q "is not the bridge folder of an earlier" <<<"$out" \
  && [ -L "$install_dir/bridge" ] && [ "$(cat "$t/elsewhere/AlBridge.dll")" = "keep me" ] \
  && [ ! -e "$install_dir/al-lsp" ]; then
  pass "bridge that is a link, nothing installed"
else
  fail "bridge that is a link, nothing installed" "exit $rc: $out"
fi

# The same for a file named `bridge`, and for a foreign folder in the Zed work dir.
reset_tree
mkdir -p "$install_dir"
printf 'a program\n' > "$install_dir/bridge"
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
if [ "$rc" -ne 0 ] && [ "$(cat "$install_dir/bridge")" = "a program" ] && [ ! -e "$install_dir/al-lsp" ]; then
  pass "file named bridge, nothing installed"
else
  fail "file named bridge, nothing installed" "exit $rc: $out"
fi
reset_tree
mkdir -p "$work_dir/dev/bridge"
printf 'keep me\n' > "$work_dir/dev/bridge/notes.txt"
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
if [ "$rc" -ne 0 ] && grep -qF "$work_dir/dev/bridge" <<<"$out" \
  && [ "$(cat "$work_dir/dev/bridge/notes.txt")" = "keep me" ] && [ ! -e "$install_dir/al-lsp" ]; then
  pass "foreign bridge folder in the work dir, nothing installed"
else
  fail "foreign bridge folder in the work dir, nothing installed" "exit $rc: $out"
fi

# The bridge of an earlier install is replaced as a whole, and an empty
# `bridge` folder is taken over.
reset_tree
mkdir -p "$install_dir/bridge" "$work_dir/dev/bridge"
printf 'old bridge\n' > "$install_dir/bridge/AlBridge.dll"
printf 'left over\n' > "$install_dir/bridge/Old.Dependency.dll"
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
if [ "$rc" -eq 0 ] && [ "$(cat "$install_dir/bridge/AlBridge.dll")" = bridge ] \
  && [ ! -e "$install_dir/bridge/Old.Dependency.dll" ] \
  && [ "$(cat "$work_dir/dev/bridge/AlBridge.dll")" = bridge ]; then
  pass "earlier bridge replaced, empty bridge folder taken over"
else
  fail "earlier bridge replaced, empty bridge folder taken over" "exit $rc: $out"
fi

# Our symlink alias becomes a regular copy of al-explorer.
reset_tree
mkdir -p "$install_dir"
ln -s "$install_dir/al-explorer" "$install_dir/al"
rc=0
out=$(run_make "$repo" -s install-files 2>&1) || rc=$?
if [ "$rc" -eq 0 ] && [ ! -L "$install_dir/al" ] && [ -f "$install_dir/al" ] \
  && cmp -s "$install_dir/al" "$install_dir/al-explorer"; then
  pass "symlink alias becomes a copy of al-explorer"
else
  fail "symlink alias becomes a copy of al-explorer" "exit $rc: $out"
fi

# XDG data dir decides the work dir when ZED_WORK_DIR is not given.
if [ "$(uname -s)" = Linux ]; then
  rc=0
  out=$(env -u CARGO_TARGET_DIR -u ZED_WORK_DIR HOME="$home_dir" XDG_DATA_HOME="$xdg_dir" \
    make -s -C "$repo" TARGET_DIR="$target_dir" INSTALL_DIR="$install_dir" ZED_EXT_DIR="$ext_dir" \
    print-zed-work-dir 2>&1) || rc=$?
  if [ "$rc" -eq 0 ] && [ "$out" = "$xdg_dir/zed/extensions/work/al" ]; then
    pass "XDG_DATA_HOME sets the work dir"
  else
    fail "XDG_DATA_HOME sets the work dir" "exit $rc: $out"
  fi
else
  echo "skip - XDG work dir (not Linux)"
fi

# Every cargo build line comes before the install-files recipe.
rc=0
out=$(run_make "$repo" -n install 2>&1) || rc=$?
cargo_last=$(grep -n 'cargo build' <<<"$out" | tail -1 | cut -d: -f1) || true
cargo_count=$(grep -c 'cargo build' <<<"$out" || true)
files_guard=$(grep -nF 'MINGW*|MSYS*|CYGWIN*' <<<"$out" | tail -1 | cut -d: -f1) || true
if [ "$rc" -eq 0 ] && [ -n "$cargo_last" ] && [ -n "$files_guard" ] \
  && [ "$cargo_count" -ge 3 ] && [ "$cargo_last" -lt "$files_guard" ]; then
  pass "make -n install: cargo builds before install-files"
else
  fail "make -n install: cargo builds before install-files" "exit $rc, last cargo line $cargo_last, install-files guard line $files_guard: $out"
fi

# Under parallel make the copy waits for the builds. A stub cargo holds the
# al-lsp build on a FIFO until the wasm build has finished and a watcher has
# looked for an early copy, then writes a new al-lsp. The installed al-lsp must
# be that new one. The same case then runs on a copy of the Makefile in which
# install-files and install-status are plain prerequisites of install, and has
# to report the early copy there. The serial dry run above passes for both.
par_dir=$t/par
par_mutated=$t/par-mutated
par_bin=$t/par-bin
mkdir -p "$par_dir/scripts" "$par_mutated/scripts" "$par_bin"
cp "$repo/Makefile" "$repo/extension.toml" "$par_dir/"
cp "$repo/extension.toml" "$par_mutated/"
tab=$'\t'
sed -e 's/^install: install-build wasm$/install: install-build wasm install-files install-status/' \
  -e "/^${tab}@\$(MAKE) --no-print-directory install-files\$/d" \
  -e "/^${tab}@\$(MAKE) --no-print-directory install-status\$/d" \
  "$repo/Makefile" > "$par_mutated/Makefile"
stub "$par_dir/scripts/check-zed-wasm-component.sh" 'exit 0'
stub "$par_mutated/scripts/check-zed-wasm-component.sh" 'exit 0'
cat > "$par_bin/cargo" <<'STUB'
#!/bin/sh
case " $* " in
  *" -p al-lsp "*)
    : > "$PAR_MARKS/lsp-started"
    read -r _ < "$PAR_FIFO"
    printf '#!/bin/sh\necho "al-lsp 9.9.9 (parallel)"\n' > "$PAR_TARGET/editor/al-lsp.new"
    chmod 755 "$PAR_TARGET/editor/al-lsp.new"
    mv -f "$PAR_TARGET/editor/al-lsp.new" "$PAR_TARGET/editor/al-lsp"
    ;;
  *" -p al-explorer "*) ;;
  *" -p zed-al "*) : > "$PAR_MARKS/wasm-done" ;;
  *) echo "stub cargo: unexpected arguments: $*" >&2; exit 1 ;;
esac
STUB
chmod 755 "$par_bin/cargo"

# $1 = directory with the Makefile to run. Sets par_rc, par_out, par_early and
# par_version.
parallel_install_case() {
  local dir=$1 fifo=$t/par-fifo marks=$t/par-marks watcher i
  reset_tree
  rm -rf "$marks" "$fifo"
  mkdir -p "$marks"
  mkfifo "$fifo"
  # Held open for reading and writing, so neither side blocks on the open and
  # the release line stays in the pipe until the stub reads it.
  exec 9<>"$fifo"
  (
    i=0
    until [ -e "$marks/lsp-started" ] && [ -e "$marks/wasm-done" ]; do
      i=$((i + 1))
      [ "$i" -le 600 ] || break
      sleep 0.1
    done
    i=0
    while [ "$i" -lt 30 ]; do
      if [ -e "$install_dir/al-lsp" ] || [ -e "$install_dir/.al-install.tmp" ]; then
        : > "$marks/early-copy"
        break
      fi
      i=$((i + 1))
      sleep 0.1
    done
    echo go >&9
  ) &
  watcher=$!
  par_rc=0
  par_out=$(PAR_FIFO="$fifo" PAR_MARKS="$marks" PAR_TARGET="$target_dir" PATH="$par_bin:$PATH" \
    run_make "$dir" -j4 install 2>&1) || par_rc=$?
  wait "$watcher" || true
  exec 9>&-
  par_early=no
  [ ! -e "$marks/early-copy" ] || par_early=yes
  par_version=$("$install_dir/al-lsp" --version 2>/dev/null || true)
}

parallel_install_case "$par_dir"
if [ "$par_rc" -eq 0 ] && [ "$par_early" = no ] && [ "$par_version" = "al-lsp 9.9.9 (parallel)" ] \
  && [ "$(cat "$work_dir/dev/BUILD")" = "al-lsp 9.9.9 (parallel)" ]; then
  pass "make -j4 install: the copy takes the al-lsp the build has just written"
else
  fail "make -j4 install: the copy takes the al-lsp the build has just written" "exit $par_rc, early copy $par_early, installed '$par_version': $par_out"
fi

if grep -qx 'install: install-build wasm install-files install-status' "$par_mutated/Makefile" \
  && ! grep -q -- '--no-print-directory install-status' "$par_mutated/Makefile"; then
  parallel_install_case "$par_mutated"
  if [ "$par_early" = yes ] && [ "$par_version" != "al-lsp 9.9.9 (parallel)" ]; then
    pass "make -j4 install: install steps as plain prerequisites are caught copying early"
  else
    fail "make -j4 install: install steps as plain prerequisites are caught copying early" "exit $par_rc, early copy $par_early, installed '$par_version': $par_out"
  fi
else
  fail "make -j4 install: mutated Makefile" "the install rule no longer has the form this case rewrites"
fi

# install-build writes the al-explorer build messages, which install-files reads.
rc=0
out=$(run_make "$repo" -n install-build 2>&1) || rc=$?
if [ "$rc" -eq 0 ] && grep -qF -- "-p al-explorer --bin al-explorer --message-format=json-render-diagnostics > \"$target_dir/editor/al-explorer-build-messages.json\"" <<<"$out"; then
  pass "install-build writes the al-explorer build messages"
else
  fail "install-build writes the al-explorer build messages" "exit $rc: $out"
fi

# repro-artifacts refuses to regenerate over uncommitted changes in languages/.
mkdir -p "$repro_dir/languages/al"
cp "$repo/Makefile" "$repro_dir/Makefile"
tgit() { env HOME="$home_dir" git -C "$repro_dir" -c user.name=test -c user.email=test@example.invalid -c commit.gpgsign=false "$@"; }
git init -q "$repro_dir"
: > "$repro_dir/languages/al/config.toml"
tgit add languages/al/config.toml
tgit commit -q -m fixture
printf 'changed\n' >> "$repro_dir/languages/al/config.toml"
rc=0
out=$(run_make "$repro_dir" -s repro-artifacts 2>&1) || rc=$?
if [ "$rc" -ne 0 ] && grep -q 'commit or stash languages/ first' <<<"$out" \
  && grep -q changed "$repro_dir/languages/al/config.toml"; then
  pass "repro-artifacts stops on uncommitted languages/"
else
  fail "repro-artifacts stops on uncommitted languages/" "exit $rc: $out"
fi

# The watch script rejects unknown options before it builds anything, and it
# runs the install-lsp route and not the old ~/.local/bin copy.
rc=0
out=$(cd "$repo" && env -u XDG_DATA_HOME -u CARGO_TARGET_DIR -u ZED_WORK_DIR HOME="$home_dir" \
  bash scripts/dev-watch.sh --bogus 2>&1) || rc=$?
if [ "$rc" -eq 2 ] && grep -q 'unknown option' <<<"$out"; then
  pass "dev-watch.sh --bogus exits 2"
else
  fail "dev-watch.sh --bogus exits 2" "exit $rc: $out"
fi
if grep -q 'install-lsp' "$repo/scripts/dev-watch.sh"; then
  pass "dev-watch.sh runs install-lsp"
else
  fail "dev-watch.sh runs install-lsp" "no install-lsp in scripts/dev-watch.sh"
fi
if grep -q '\.local/bin' "$repo/scripts/dev-watch.sh"; then
  fail "dev-watch.sh has no .local/bin copy" "scripts/dev-watch.sh names .local/bin"
else
  pass "dev-watch.sh has no .local/bin copy"
fi

# Windows guard on a real run: nothing is written.
reset_tree
rc=0
out=$(run_make "$repo" -s install-files UNAME_S=MINGW64_NT 2>&1) || rc=$?
ext_version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo/extension.toml" | head -1)
if [ "$rc" -ne 0 ] && grep -q 'Error 1' <<<"$out" && grep -q 'supports Linux and macOS' <<<"$out" \
  && grep -qF -- "--branch v$ext_version https://" <<<"$out" && grep -q 'README, Installation' <<<"$out" \
  && [ ! -e "$install_dir" ] && [ ! -e "$work_dir" ]; then
  pass "Windows guard stops install-files"
else
  fail "Windows guard stops install-files" "exit $rc: $out"
fi

# Windows guard as the first recipe line, checked with a dry run. install-build
# is not run for real here.
out=$(run_make "$repo" -n install-build UNAME_S=MINGW64_NT --no-print-directory 2>&1)
first=${out%%$'\n'*}
if [[ $first == *'case "MINGW64_NT" in'* ]]; then
  pass "install-build starts with the Windows guard"
else
  fail "install-build starts with the Windows guard" "first line: $first"
fi
out=$(run_make "$repo" -n install-files UNAME_S=MINGW64_NT --no-print-directory 2>&1)
first=${out%%$'\n'*}
if [[ $first == *'case "MINGW64_NT" in'* ]]; then
  pass "install-files starts with the Windows guard"
else
  fail "install-files starts with the Windows guard" "first line: $first"
fi

if [ "$failures" -ne 0 ]; then
  echo "test-dev-install: $failures failed"
  exit 1
fi
echo "test-dev-install: all passed"
