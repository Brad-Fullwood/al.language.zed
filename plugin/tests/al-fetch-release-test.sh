#!/usr/bin/env bash
#
# Regression tests for al-fetch-release.sh and plugin/evals/run.sh:
#
#   A symlink or a directory named al-lsp or al-explorer in the release
#   archive is refused before install.
#   A failed install step (mkdir, mv or rm) is named in the refusal. The
#   report does not claim anything was installed.
#   An archive that lacks a file the listing names under the archive's name
#   is refused.
#   With no listing digest pinned, or a listing whose digest differs from the
#   pin, nothing is downloaded past the listing. The shipped digest applies
#   to the shipped tag only.
#   An interrupted earlier install is replaced and its stale folders
#   removed. Only a healthy install of the pinned tag is reused offline.
#   A new tag upgrades the managed pair. A new digest for the same tag
#   is refused, and a failed upgrade preserves the previous pair.
#   Two runs at once leave one verified install, with the lock taken by
#   flock or by perl. A held lock is waited for, a dead holder's is not.
#   Without flock and perl the install is refused before any folder moves.
#   A missing or mismatched al-lsp skips an eval case by name, with the
#   reason al-explorer gave.
#   al-bin.sh --resolve prints the default data directory when
#   CLAUDE_PLUGIN_DATA is unset, and nothing (exit 127) when no install exists.
#   An install in AL_BIN_DIR is found, so the fetch script makes no request.
#   An archive whose al-lsp and al-explorer are mode 0644 installs both
#   executable.
#   al-bin.sh --resolve prefers target/editor to target/release in one
#   checkout.
#   A complete pair under CARGO_TARGET_DIR is found before target/release in
#   the checkout.
#
# Serves small archives over a local python3 -m http.server: curl in
# al-fetch-release.sh restricts --proto to https/http, so a file:// URL
# would be refused before any of this ran.
#
# Run directly, or via `make plugin-validate`.

set -eu

# The caller's cargo target dir must not satisfy the lookup.
unset CARGO_TARGET_DIR

root="$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)"

fail() {
	printf 'al-fetch-release-test: FAIL: %s\n' "$1" >&2
	exit 1
}

pass() {
	printf 'al-fetch-release-test: ok: %s\n' "$1"
}

work="$(mktemp -d "${TMPDIR:-/tmp}/al-fetch-release-test.XXXXXX")"
server_pid=""
cleanup() {
	if [ -n "$server_pid" ]; then
		kill "$server_pid" >/dev/null 2>&1 || true
		wait "$server_pid" 2>/dev/null || true
	fi
	rm -rf "$work"
}
trap cleanup EXIT

# al-fetch-release.sh and al-bin.sh run from a copy outside the checkout.
# al-bin.sh walks up from the plugin looking for target/editor, target/release
# and target/debug, so a checkout that has been built would satisfy every
# lookup below. run.sh stays in the checkout: it reads the fixture project
# there and takes al-lsp from beside AL_EXPLORER_BIN or from PATH.
cp -R "$root/plugin" "$work/plugin"
fetch_script="$work/plugin/scripts/al-fetch-release.sh"
bin_script="$work/plugin/scripts/al-bin.sh"
eval_runner="$root/plugin/evals/run.sh"

sha256_of() {
	if command -v sha256sum >/dev/null 2>&1; then
		sha256sum "$1" | cut -d' ' -f1
	else
		shasum -a 256 "$1" | cut -d' ' -f1
	fi
}

# This machine has a real al-explorer/al-lsp installed for development, which
# would otherwise short-circuit both scripts under test ("already on PATH;
# nothing to download", or a real daemon answering every eval check). Strip
# any PATH entry that holds either binary. curl, tar, sha256sum, python3 and
# jq live elsewhere and are unaffected.
path_without_binaries() {
	local dir filtered="" dirs
	IFS=':' read -ra dirs <<<"$PATH"
	for dir in "${dirs[@]}"; do
		if [ -x "$dir/al-explorer" ] || [ -x "$dir/al-lsp" ]; then
			continue
		fi
		filtered="${filtered:+$filtered:}$dir"
	done
	printf '%s\n' "$filtered"
}
test_path="$(path_without_binaries)"

plat_os=""
case "$(uname -s)" in
Linux) plat_os="linux" ;;
Darwin) plat_os="macos" ;;
*) fail "unsupported test platform: $(uname -s)" ;;
esac
plat_arch=""
case "$(uname -m)" in
x86_64 | amd64) plat_arch="x86_64" ;;
arm64 | aarch64) plat_arch="aarch64" ;;
*) fail "unsupported test platform: $(uname -m)" ;;
esac
asset_name="al-${plat_os}-${plat_arch}.tar.gz"

serve_dir="$work/serve"
mkdir -p "$serve_dir"

command -v python3 >/dev/null 2>&1 || fail "python3 is required to serve the test archives"

port=$((20000 + (RANDOM % 20000)))
base_url="http://127.0.0.1:$port"
python3 -m http.server "$port" --directory "$serve_dir" --bind 127.0.0.1 \
	>"$work/server.log" 2>&1 &
server_pid=$!

ready=0
i=0
while [ "$i" -lt 50 ]; do
	if curl -s -o /dev/null "$base_url/"; then
		ready=1
		break
	fi
	sleep 0.1
	i=$((i + 1))
done
[ "$ready" -eq 1 ] || fail "local http server on $base_url did not come up"

# $1 = CLAUDE_PLUGIN_DATA for this attempt, $2 = AL_PIN_CHECKSUMS_SHA256.
# fetch_path, when set, replaces test_path as the script's PATH.
run_fetch_pinned() {
	PATH="${fetch_path:-$test_path}" \
		CLAUDE_PLUGIN_DATA="$1" \
		AL_RELEASE_BASE_URL="$base_url" \
		AL_ALLOW_INSECURE_RELEASE_URL=1 \
		AL_PIN_CHECKSUMS_SHA256="$2" \
		bash "$fetch_script"
}

# $1 = CLAUDE_PLUGIN_DATA for this attempt. Pins the listing being served, so
# the scenarios that test the archive get past the pin check.
run_fetch() {
	run_fetch_pinned "$1" "$(sha256_of "$serve_dir/binary-checksums.txt")"
}

# How many times the server has been asked for the archive so far.
archive_requests() {
	grep -cF "\"GET /$asset_name " "$work/server.log" || true
}

# How many requests the server has logged so far, for any path.
request_count() {
	grep -c '"GET /' "$work/server.log" || true
}

# $1 = directory to write al-explorer and al-lsp into, $2 = text that sets
# this release's bytes apart. Serves the pair as the archive and writes the
# listing for it.
serve_release() {
	local stage="$1" marker="$2"
	rm -rf "$stage"
	mkdir -p "$stage"
	printf '#!/bin/sh\necho "explorer %s"\n' "$marker" >"$stage/al-explorer"
	printf '#!/bin/sh\necho "lsp %s"\n' "$marker" >"$stage/al-lsp"
	chmod +x "$stage/al-explorer" "$stage/al-lsp"
	(cd "$stage" && tar -czf "$serve_dir/$asset_name" al-explorer al-lsp)
	{
		printf '%s  %s/al-explorer\n' "$(sha256_of "$stage/al-explorer")" "$asset_name"
		printf '%s  %s/al-lsp\n' "$(sha256_of "$stage/al-lsp")" "$asset_name"
	} >"$serve_dir/binary-checksums.txt"
}

# ── a symlinked al-lsp is refused ───────────────────────────────────
scenario_symlink_member() {
	local stage="$work/stage-symlink" data="$work/data-symlink" out rc
	rm -rf "$stage" "$data"
	mkdir -p "$stage"
	printf 'explorer-bytes\n' >"$stage/al-explorer"
	chmod +x "$stage/al-explorer"
	ln -s /bin/sh "$stage/al-lsp"
	(cd "$stage" && tar -czf "$serve_dir/$asset_name" al-explorer al-lsp)
	printf '%s  %s/al-explorer\n' "$(sha256_of "$stage/al-explorer")" "$asset_name" \
		>"$serve_dir/binary-checksums.txt"

	out="$(run_fetch "$data" 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "symlink member: al-fetch-release.sh exited $rc, its contract is always 0. Output: $out"
	printf '%s\n' "$out" | grep -qF "not a regular file or a directory" ||
		fail "symlink member: expected a 'not a regular file or a directory' refusal. Output: $out"
	[ ! -e "$data/bin/al-lsp" ] ||
		fail "symlink member: al-lsp was installed although it was a symlink"
	pass "a symlinked al-lsp is refused, not installed"
}

# ── a directory named al-lsp is refused ─────────────────────────────
scenario_directory_member() {
	local stage="$work/stage-dir" data="$work/data-dir" out rc
	rm -rf "$stage" "$data"
	mkdir -p "$stage/al-lsp"
	printf 'explorer-bytes\n' >"$stage/al-explorer"
	chmod +x "$stage/al-explorer"
	printf 'inner\n' >"$stage/al-lsp/inner"
	(cd "$stage" && tar -czf "$serve_dir/$asset_name" al-explorer al-lsp)
	{
		printf '%s  %s/al-explorer\n' "$(sha256_of "$stage/al-explorer")" "$asset_name"
		printf '%s  %s/al-lsp/inner\n' "$(sha256_of "$stage/al-lsp/inner")" "$asset_name"
	} >"$serve_dir/binary-checksums.txt"

	out="$(run_fetch "$data" 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "directory member: al-fetch-release.sh exited $rc, its contract is always 0. Output: $out"
	printf '%s\n' "$out" | grep -qF "al-lsp as something other than a regular file" ||
		fail "directory member: expected an 'al-lsp as something other than a regular file' refusal. Output: $out"
	[ ! -d "$data/bin" ] ||
		fail "directory member: something was installed into $data/bin"
	pass "a directory named al-lsp is refused, not installed"
}

# ── a failed install step is named and nothing is reported installed ─
scenario_failed_install_step() {
	local stage="$work/stage-good" blocker="$work/blocker-file" data out rc
	rm -rf "$stage"
	mkdir -p "$stage"
	printf 'explorer-bytes\n' >"$stage/al-explorer"
	printf 'lsp-bytes\n' >"$stage/al-lsp"
	chmod +x "$stage/al-explorer" "$stage/al-lsp"
	(cd "$stage" && tar -czf "$serve_dir/$asset_name" al-explorer al-lsp)
	{
		printf '%s  %s/al-explorer\n' "$(sha256_of "$stage/al-explorer")" "$asset_name"
		printf '%s  %s/al-lsp\n' "$(sha256_of "$stage/al-lsp")" "$asset_name"
	} >"$serve_dir/binary-checksums.txt"

	# A regular file where a directory needs to go: mkdir -p fails on any
	# platform, without relying on permission bits (which root ignores).
	rm -f "$blocker"
	printf 'not a directory\n' >"$blocker"
	data="$blocker/data"

	out="$(run_fetch "$data" 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "failed install step: al-fetch-release.sh exited $rc, its contract is always 0. Output: $out"
	if printf '%s\n' "$out" | grep -qF "installed al-lsp and al-explorer"; then
		fail "failed install step: reported installed although $data could not be created. Output: $out"
	fi
	printf '%s\n' "$out" | grep -qF "could not create $data" ||
		fail "failed install step: expected a refusal naming the 'create $data' step. Output: $out"
	pass "a failed install step is named and nothing is reported installed"
}

# ── an archive that lacks a listed bridge file is refused ───────────
# Every extracted file is listed and matches, and al-explorer and al-lsp are
# at the root, so only the check that every listed file was extracted stops
# this install. check_bridge_files in src/lib.rs refuses the same archive.
scenario_missing_listed_file() {
	local stage="$work/stage-missing" data="$work/data-missing" out rc
	rm -rf "$stage" "$data"
	mkdir -p "$stage/bridge"
	printf 'explorer-bytes\n' >"$stage/al-explorer"
	printf 'lsp-bytes\n' >"$stage/al-lsp"
	chmod +x "$stage/al-explorer" "$stage/al-lsp"
	printf 'dep-bytes\n' >"$stage/bridge/Dep.dll"
	(cd "$stage" && tar -czf "$serve_dir/$asset_name" al-explorer al-lsp bridge/Dep.dll)
	{
		printf '%s  %s/al-explorer\n' "$(sha256_of "$stage/al-explorer")" "$asset_name"
		printf '%s  %s/al-lsp\n' "$(sha256_of "$stage/al-lsp")" "$asset_name"
		printf '%s  %s/bridge/AlBridge.dll\n' \
			"0000000000000000000000000000000000000000000000000000000000000000" "$asset_name"
		printf '%s  %s/bridge/Dep.dll\n' "$(sha256_of "$stage/bridge/Dep.dll")" "$asset_name"
		printf '%s  %s/al-lsp\n' \
			"1111111111111111111111111111111111111111111111111111111111111111" "al-other-platform.tar.gz"
	} >"$serve_dir/binary-checksums.txt"

	out="$(run_fetch "$data" 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "missing listed file: al-fetch-release.sh exited $rc, its contract is always 0. Output: $out"
	printf '%s\n' "$out" | grep -qF "$asset_name/bridge/AlBridge.dll is listed in binary-checksums.txt but was not extracted" ||
		fail "missing listed file: expected a refusal naming $asset_name/bridge/AlBridge.dll. Output: $out"
	if printf '%s\n' "$out" | grep -qF "al-other-platform.tar.gz"; then
		fail "missing listed file: a name listed under another asset was reported. Output: $out"
	fi
	[ ! -d "$data/bin" ] ||
		fail "missing listed file: something was installed into $data/bin"
	pass "an archive that lacks a listed bridge file is refused, not installed"
}

# ── with no pinned listing digest nothing is downloaded ─────────────
# AL_PIN_CHECKSUMS_SHA256=unset is what a tag without a shipped pin gets, and
# the script refuses before any request.
scenario_unpinned_listing() {
	local data="$work/data-unpinned" out rc before
	rm -rf "$data"
	serve_release "$work/stage-unpinned" unpinned
	before="$(archive_requests)"

	out="$(env PATH="$test_path" \
		CLAUDE_PLUGIN_DATA="$data" \
		AL_RELEASE_BASE_URL="$base_url" \
		AL_ALLOW_INSECURE_RELEASE_URL=1 \
		AL_PIN_CHECKSUMS_SHA256=unset \
		bash "$fetch_script" 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "unpinned listing: al-fetch-release.sh exited $rc, its contract is always 0. Output: $out"
	printf '%s\n' "$out" | grep -qF "automatic download is off in this plugin version" ||
		fail "unpinned listing: expected the refusal that automatic download is off. Output: $out"
	printf '%s\n' "$out" | grep -qF "make install" ||
		fail "unpinned listing: expected the refusal to name make install. Output: $out"
	[ "$(archive_requests)" = "$before" ] ||
		fail "unpinned listing: the archive was requested although no listing digest is pinned"
	[ ! -d "$data/bin" ] ||
		fail "unpinned listing: something was installed into $data/bin"
	pass "with no pinned listing digest nothing is downloaded or installed"
}

# ── the shipped pin applies to the shipped tag only ─────────────────
# With no digest in the environment the script uses the digest it ships for
# AL_RELEASE_TAG, so a listing other than that release's is refused before
# the archive is fetched. Another tag without a digest turns download off.
scenario_shipped_pin() {
	local data="$work/data-shipped" out rc before shipped_tag shipped_pin
	rm -rf "$data"
	shipped_tag="$(sed -n 's/^AL_SHIPPED_PIN_TAG="\(.*\)"$/\1/p' "$fetch_script")"
	shipped_pin="$(sed -n 's/^AL_SHIPPED_PIN_SHA256="\(.*\)"$/\1/p' "$fetch_script")"
	[ "${#shipped_pin}" -eq 64 ] || fail "shipped pin: no 64 character digest in $fetch_script"
	[ -n "$shipped_tag" ] || fail "shipped pin: no AL_SHIPPED_PIN_TAG in $fetch_script"
	serve_release "$work/stage-shipped" shipped
	before="$(archive_requests)"

	out="$(env -u AL_PIN_CHECKSUMS_SHA256 PATH="$test_path" CLAUDE_PLUGIN_DATA="$data" \
		AL_RELEASE_BASE_URL="$base_url" AL_ALLOW_INSECURE_RELEASE_URL=1 \
		AL_PIN_RELEASE_TAG="$shipped_tag" bash "$fetch_script" 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "shipped pin: al-fetch-release.sh exited $rc. Output: $out"
	printf '%s\n' "$out" | grep -qF "pins $shipped_pin" ||
		fail "shipped pin: expected the refusal to name the shipped digest $shipped_pin. Output: $out"
	[ "$(archive_requests)" = "$before" ] ||
		fail "shipped pin: the archive was requested although the listing differs from the shipped pin"
	[ ! -d "$data/bin" ] || fail "shipped pin: something was installed into $data/bin"

	before="$(request_count)"
	out="$(env -u AL_PIN_CHECKSUMS_SHA256 PATH="$test_path" CLAUDE_PLUGIN_DATA="$data" \
		AL_RELEASE_BASE_URL="$base_url" AL_ALLOW_INSECURE_RELEASE_URL=1 \
		AL_PIN_RELEASE_TAG=v99.0.0 bash "$fetch_script" 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "other tag: al-fetch-release.sh exited $rc. Output: $out"
	printf '%s\n' "$out" | grep -qF "no binary-checksums.txt digest is pinned for release v99.0.0" ||
		fail "other tag: expected download to be off for a tag without a pin. Output: $out"
	[ "$(request_count)" = "$before" ] || fail "other tag: a request was made for a tag without a pin"
	pass "the shipped digest pins the shipped tag, and another tag without a digest downloads nothing"
}

# ── an interrupted earlier install is replaced, a working one is kept ─
# A run stopped part way leaves an incomplete bin and stale bin.new and
# bin.old. The next run installs over them and removes the stale folders. A
# new digest for the same tag must not displace that recovered install.
scenario_interrupted_install() {
	local data="$work/data-interrupted" out rc before
	rm -rf "$data"
	mkdir -p "$data/bin" "$data/bin.new" "$data/bin.old"
	printf '#!/bin/sh\necho "lsp half"\n' >"$data/bin/al-lsp"
	chmod +x "$data/bin/al-lsp"
	printf 'partial\n' >"$data/bin.new/al-explorer"
	printf 'partial\n' >"$data/bin.old/al-explorer"
	serve_release "$work/stage-interrupted" recovered

	out="$(run_fetch "$data" 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "interrupted install: al-fetch-release.sh exited $rc. Output: $out"
	[ "$("$data/bin/al-lsp")" = "lsp recovered" ] ||
		fail "interrupted install: the verified al-lsp did not replace the incomplete one. Output: $out"
	[ "$("$data/bin/al-explorer")" = "explorer recovered" ] ||
		fail "interrupted install: the verified al-explorer was not installed. Output: $out"
	{ [ ! -e "$data/bin.new" ] && [ ! -e "$data/bin.old" ]; } ||
		fail "interrupted install: a stale bin.new or bin.old is left in $data"

	serve_release "$work/stage-interrupted-2" newer
	before="$(request_count)"
	out="$(run_fetch "$data" 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "kept install: al-fetch-release.sh exited $rc. Output: $out"
	[[ "$out" = *"different listing digest for the same tag"* ]] || fail "same-tag change not refused: $out"
	[ "$(request_count)" = "$before" ] || fail "kept install: same-tag digest change made a request"
	[ "$("$data/bin/al-lsp")" = "lsp recovered" ] || fail "kept install: the working install was replaced"
	pass "an interrupted install is replaced and cleaned up, and a working install is kept"
}

# A failed repair must not leave a known-bad executable on the MCP path.
scenario_failed_repair() {
	local data="$work/data-damaged" stage="$work/stage-damaged" pin actual status path
	local AL_PIN_RELEASE_TAG=v1
	export AL_PIN_RELEASE_TAG
	serve_release "$stage" intact
	pin="$(sha256_of "$serve_dir/binary-checksums.txt")"
	run_fetch "$data" >"$work/initial.out" 2>&1
	ln -s "$data/bin" "$work/damaged-alias"
	printf '#!/bin/sh\necho damaged >&2\necho REJECTED\n' >"$data/bin/al-lsp"
	mv "$serve_dir/binary-checksums.txt" "$work/offline"
	fetch_path="$work/damaged-alias:$test_path" run_fetch_pinned "$data" "$pin" >"$work/failed-repair.out" 2>&1
	for path in "$test_path" "$data/bin:$test_path" "$work/damaged-alias:$test_path"; do
		status=0
		actual="$(CLAUDE_PLUGIN_DATA="$data" PATH="$path" bash "$bin_script" al-lsp mcp 2>"$work/damaged.err")" || status="$?"
		if [ "$status" -ne 127 ] || [ -n "$actual" ]; then
			fail "failed repair ran a rejected MCP executable (exit $status, stdout '$actual')"
		fi
		if CLAUDE_PLUGIN_DATA="$data" PATH="$path" bash "$bin_script" --resolve >/dev/null; then
			fail "failed repair still resolved the rejected tools"
		fi
	done
	mv "$work/offline" "$serve_dir/binary-checksums.txt"
	run_fetch "$data" >"$work/recovered.out" 2>&1
	actual="$(CLAUDE_PLUGIN_DATA="$data" PATH="$work/damaged-alias:$test_path" bash "$bin_script" al-lsp mcp)"
	[ "$actual" = 'lsp intact' ] || fail "retry did not restore the verified MCP executable"
	# The same protection applies to a damaged older tag when a filesystem
	# error prevents quarantine by rename.
	AL_PIN_RELEASE_TAG=v2
	printf '#!/bin/sh\necho REJECTED\n' >"$data/bin/al-lsp"
	mkdir -p "$work/no-rename"
	printf '#!/bin/sh\nexit 1\n' >"$work/no-rename/mv"
	chmod +x "$work/no-rename/mv"
	fetch_path="$work/no-rename:$test_path" run_fetch_pinned "$data" "$pin" >"$work/rename-refused.out" 2>&1
	[ -d "$data/bin/.al-rejected" ] || fail "unmovable cache not disabled"
	status=0
	actual="$(CLAUDE_PLUGIN_DATA="$data" PATH="$work/damaged-alias:$test_path" bash "$bin_script" al-lsp mcp 2>"$work/rejected.err")" || status="$?"
	if [ "$status" -ne 127 ] || [ -n "$actual" ]; then
		fail "unmovable damaged tools executed"
	fi
	run_fetch "$data" >"$work/repaired.out" 2>&1
	[ "$("$data/bin/al-lsp")" = "lsp intact" ] || fail "could not recover a disabled cache"
	pass "failed repair blocks rejected tools on PATH and in the managed cache until a verified retry"
}

scenario_managed_upgrade() {
	local data="$work/data-upgrade" stage="$work/stage-upgrade" before out shim="$work/shim"
	local AL_PIN_RELEASE_TAG=v1
	export AL_PIN_RELEASE_TAG
	serve_release "$stage" legacy
	mkdir -p "$data"
	cp -R "$stage" "$data/bin"
	ln -s "$data/bin" "$work/path-alias"
	serve_release "$stage" first
	before="$(request_count)"
	out="$(CLAUDE_PLUGIN_DATA="$data" PATH="$test_path" bash "$bin_script" al-lsp)"
	[ "$out" = "lsp legacy" ] || fail "ordinary command lost the working legacy pair"
	[ "$(request_count)" = "$before" ] || fail "ordinary command fetched a release"
	fetch_path="$work/path-alias:$test_path" run_fetch "$data" >"$work/upgrade.out" 2>&1
	[ "$("$data/bin/al-lsp")" = "lsp first" ] || fail "unmarked cache on PATH blocked upgrade"

	AL_PIN_RELEASE_TAG=v2
	fetch_path="$stage:$test_path" run_fetch "$data" >"$work/external.out" 2>&1
	[ "$(request_count)" -eq "$((before + 2))" ] || fail "external installation on PATH caused a download"
	serve_release "$stage" second
	mkdir -p "$stage/bridge"
	printf 'bridge-v2\n' >"$stage/bridge/AlBridge.dll"
	printf '%s  %s/bridge/AlBridge.dll\n' "$(sha256_of "$stage/bridge/AlBridge.dll")" "$asset_name" >>"$serve_dir/binary-checksums.txt"
	(cd "$stage" && tar -czf "$serve_dir/$asset_name" al-explorer al-lsp bridge)
	run_fetch_pinned "$data" "$(printf '%064d' 0)" >"$work/bad-pin.out" 2>&1
	[ "$("$data/bin/al-lsp")" = "lsp first" ] || fail "bad pin displaced the working pair"

	mkdir -p "$shim"
	cat >"$shim/mv" <<'SH'
#!/bin/sh
case "$1" in
	--help | */bin.new) exit 1 ;;
esac
exec /bin/mv "$@"
SH
	chmod +x "$shim/mv"
	out="$(fetch_path="$shim:$test_path" run_fetch "$data" 2>&1)"
	[[ "$out" = *"could not move"* ]] || fail "failed swap was not reported: $out"
	[ "$("$data/bin/al-lsp")" = "lsp first" ] || fail "failed swap lost the previous install"
	mv "$data/bin" "$data/bin.old"
	run_fetch_pinned "$data" "$(printf '%064d' 0)" >"$work/interrupted.out" 2>&1
	[ "$("$data/bin/al-lsp")" = "lsp first" ] || fail "interrupted swap lost the previous install"

	run_fetch "$data" >"$work/retry.out" 2>&1
	[ "$("$data/bin/al-lsp")" = "lsp second" ] || fail "new verified tag did not upgrade"
	[ "$("$data/bin/al-explorer")" = "explorer second" ] || fail "new tag left mixed pair"
	before="$(request_count)"
	out="$(run_fetch "$data" 2>/dev/null)"
	[ -z "$out" ] || fail "healthy install emitted context: $out"
	[ "$(request_count)" = "$before" ] || fail "healthy install contacted server"
	printf 'damaged\n' >"$data/bin/bridge/AlBridge.dll"
	run_fetch "$data" >"$work/repair.out" 2>&1
	cmp "$data/bin/bridge/AlBridge.dll" "$stage/bridge/AlBridge.dll" || fail "bridge repair failed"
	printf 'damaged\n' >"$data/bin/al-explorer"
	run_fetch "$data" >"$work/repair.out" 2>&1
	cmp "$data/bin/al-explorer" "$stage/al-explorer" || fail "binary repair failed"
	pass "managed upgrades preserve working tools on failure, repair corruption and reuse verified files offline"
}

# ── two sessions that start together leave one verified install ─────
# Only one run downloads. Its peer verifies the cache under the same lock. The kernel drops the lock when its holder dies, so the bin.lock
# file a killed run leaves behind stops nobody. The lock is taken by flock(1)
# where it exists and by perl where it does not, as on macOS.
concurrent_runs() {
	# $1 = data folder, $2 = PATH, $3 = label for messages
	local data="$1" path="$2" label="$3" pid1 pid2 rc1 rc2 outs before
	before="$(archive_requests)"
	fetch_path="$path" run_fetch "$data" >"$work/concurrent-1.out" 2>&1 &
	pid1=$!
	fetch_path="$path" run_fetch "$data" >"$work/concurrent-2.out" 2>&1 &
	pid2=$!
	wait "$pid1" && rc1=0 || rc1=$?
	wait "$pid2" && rc2=0 || rc2=$?
	outs="$(cat "$work/concurrent-1.out" "$work/concurrent-2.out")"
	[ "$(archive_requests)" -eq "$((before + 1))" ] || fail "$label: expected one shared download. Output: $outs"
	{ [ "$rc1" -eq 0 ] && [ "$rc2" -eq 0 ]; } || fail "$label: exit codes $rc1 and $rc2. Output: $outs"
	{ [ "$("$data/bin/al-lsp")" = "lsp together" ] && [ "$("$data/bin/al-explorer")" = "explorer together" ]; } ||
		fail "$label: no complete install. Output: $outs"
	if printf '%s\n' "$outs" | grep -qE "could not|held the install lock|without the lock"; then
		fail "$label: a run failed a step or ran without the lock. Output: $outs"
	fi
	{ [ ! -e "$data/bin.new" ] && [ ! -e "$data/bin.old" ]; } ||
		fail "$label: a staging folder is left in $data"
}

scenario_concurrent_installs() {
	local data="$work/data-concurrent" out rc holder child start no_flock dir entry name i dirs
	command -v flock >/dev/null 2>&1 || fail "concurrent installs: the test needs flock(1)"
	serve_release "$work/stage-concurrent" together

	for i in 1 2 3; do
		rm -rf "$data"
		concurrent_runs "$data" "$test_path" "concurrent installs, round $i"
	done

	# Two runs that both find the bin.lock file of a run killed earlier.
	rm -rf "$data"
	mkdir -p "$data"
	: >"$data/bin.lock"
	concurrent_runs "$data" "$test_path" "left lock file"

	# perl takes the lock when flock(1) is not on PATH.
	no_flock="$work/path-no-flock"
	rm -rf "$no_flock"
	mkdir -p "$no_flock"
	IFS=':' read -ra dirs <<<"$test_path"
	for dir in "${dirs[@]}"; do
		for entry in "$dir"/*; do
			name="${entry##*/}"
			{ [ "$name" != flock ] && [ -x "$entry" ] && [ ! -e "$no_flock/$name" ]; } || continue
			ln -s "$entry" "$no_flock/$name"
		done
	done
	PATH="$no_flock" command -v perl >/dev/null 2>&1 || fail "concurrent installs: the test needs perl"
	! PATH="$no_flock" command -v flock >/dev/null 2>&1 || fail "concurrent installs: flock is still on the PATH without flock"
	for i in 1 2 3; do
		rm -rf "$data"
		concurrent_runs "$data" "$no_flock" "perl lock, round $i"
	done

	# Without flock and perl no lock can be taken, and nothing is moved.
	rm -rf "$no_flock/perl"
	rm -rf "$data"
	out="$(fetch_path="$no_flock" run_fetch "$data" 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "no lock tool: al-fetch-release.sh exited $rc. Output: $out"
	printf '%s\n' "$out" | grep -qF "neither flock nor perl is on PATH" ||
		fail "no lock tool: expected a refusal naming flock and perl. Output: $out"
	{ [ ! -e "$data/bin" ] && [ ! -e "$data/bin.new" ]; } || fail "no lock tool: a folder was moved without the lock"

	# A run waits for a held lock and installs once it is released.
	rm -rf "$data"
	mkdir -p "$data"
	flock "$data/bin.lock" sleep 2 &
	holder=$!
	sleep 0.3
	start=$SECONDS
	out="$(run_fetch "$data" 2>&1)" && rc=0 || rc=$?
	wait "$holder" || true
	[ "$rc" -eq 0 ] || fail "held lock: al-fetch-release.sh exited $rc. Output: $out"
	[ $((SECONDS - start)) -ge 1 ] || fail "held lock: the run did not wait for the lock. Output: $out"
	[ "$("$data/bin/al-lsp")" = "lsp together" ] || fail "held lock: nothing was installed after the lock was released. Output: $out"

	# A holder killed with SIGKILL leaves no lock behind.
	rm -rf "$data"
	mkdir -p "$data"
	# -o: sleep does not inherit the lock, so it dies with the flock process.
	flock -o "$data/bin.lock" sleep 30 &
	holder=$!
	sleep 0.3
	child="$(pgrep -P "$holder" || true)"
	kill -KILL "$holder"
	wait "$holder" 2>/dev/null || true
	[ -z "$child" ] || kill "$child" 2>/dev/null || true
	start=$SECONDS
	out="$(run_fetch "$data" 2>&1)" && rc=0 || rc=$?
	[ $((SECONDS - start)) -lt 10 ] || fail "killed holder: the run waited for a dead holder"
	[ "$("$data/bin/al-lsp")" = "lsp together" ] || fail "killed holder: nothing was installed. Output: $out"
	pass "runs at once leave one verified install with flock or perl, a held lock is waited for and a dead holder's is not, and no lock tool refuses"
}

# ── a second release under the pinned tag is refused ────────────────
# Release A installs with its listing pinned. Release D replaces it under the
# same tag with other binaries and a listing that matches them, which is what
# deleting and uploading the assets again, or moving the tag, produces. The
# pin still names A's listing, so D is refused before its archive is fetched.
scenario_replaced_release() {
	local data_a="$work/data-release-a" data_d="$work/data-release-d" \
		pin_a listing_d out rc before
	rm -rf "$data_a" "$data_d"
	serve_release "$work/stage-release-a" original
	pin_a="$(sha256_of "$serve_dir/binary-checksums.txt")"

	out="$(run_fetch_pinned "$data_a" "$pin_a" 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "replaced release: al-fetch-release.sh exited $rc on release A. Output: $out"
	[ "$("$data_a/bin/al-lsp")" = "lsp original" ] ||
		fail "replaced release: the pinned release A did not install. Output: $out"

	serve_release "$work/stage-release-d" REPLACED
	listing_d="$(sha256_of "$serve_dir/binary-checksums.txt")"
	[ "$listing_d" != "$pin_a" ] || fail "replaced release: release D's listing matches A's"
	before="$(archive_requests)"

	out="$(run_fetch_pinned "$data_d" "$pin_a" 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "replaced release: al-fetch-release.sh exited $rc on release D. Output: $out"
	printf '%s\n' "$out" | grep -qF "$listing_d" ||
		fail "replaced release: expected the refusal to name release D's listing digest $listing_d. Output: $out"
	printf '%s\n' "$out" | grep -qF "$pin_a" ||
		fail "replaced release: expected the refusal to name the pinned digest $pin_a. Output: $out"
	if printf '%s\n' "$out" | grep -qF "installed al-lsp and al-explorer"; then
		fail "replaced release: release D was reported installed. Output: $out"
	fi
	[ "$(archive_requests)" = "$before" ] ||
		fail "replaced release: release D's archive was requested after its listing failed the pin"
	[ ! -d "$data_d/bin" ] ||
		fail "replaced release: something was installed into $data_d/bin"
	pass "a second release under the pinned tag is refused, naming both listing digests"
}

# run.sh now asks al-explorer itself whether al-lsp is usable (a preflight
# call before any case runs) instead of guessing from the filesystem, so
# these two scenarios need an al-explorer that behaves like the real one for
# that one question. This fake implements only that: it looks for al-lsp on
# PATH, the way find_al_lsp_binary does (crates/al-protocol/src/client/mod.rs)
# once no sibling binary exists, and reports the same refusal shape al-explorer
# reports on stdout when none is found or the one found answers the wrong
# version to --version. $1 is the path to write the fake binary to.
write_fake_al_explorer() {
	cat >"$1" <<'SH'
#!/bin/sh
found=""
old_ifs="$IFS"
IFS=:
for dir in $PATH; do
	if [ -x "$dir/al-lsp" ]; then
		found="$dir/al-lsp"
		break
	fi
done
IFS="$old_ifs"

if [ -z "$found" ]; then
	printf '{"error":"Cannot find al-lsp. It is normally installed beside al-explorer; this executable has no al-lsp next to it and there is none on PATH."}\n'
	exit 1
fi

version="$("$found" --version 2>/dev/null)"
printf '{"error":"The only al-lsp available is %s (%s), and this client is version 0.4.0. It is on PATH rather than beside this executable."}\n' "$found" "$version"
exit 1
SH
	chmod +x "$1"
}

# ── a missing al-lsp skips the eval case by name ────────────────────
scenario_missing_al_lsp_eval() {
	local fake_bin="$work/fake-bin" case_file="$work/scratch-case.json" out rc
	rm -rf "$fake_bin"
	mkdir -p "$fake_bin"
	write_fake_al_explorer "$fake_bin/al-explorer"

	cat >"$case_file" <<'JSON'
{
  "id": "scratch-missing-al-lsp",
  "question": "scratch case for the missing al-lsp regression test",
  "skill": "al-bc:bc-object-id-allocator",
  "fixture": "crates/al-test-harness/data/test_al_project",
  "overlay": null,
  "checks": [
    {
      "args": ["--compact", "free-ids", "--kind", "table"],
      "jq": ".nextFree",
      "expect_exact": "50101"
    }
  ]
}
JSON

	out="$(PATH="$test_path" AL_EXPLORER_BIN="$fake_bin/al-explorer" \
		bash "$eval_runner" "$case_file" 2>&1)" && rc=0 || rc=$?
	printf '%s\n' "$out" | grep -qE '^SKIP  scratch-missing-al-lsp -- Cannot find al-lsp' ||
		fail "missing al-lsp: expected an upfront SKIP naming al-lsp (exit $rc). Output: $out"
	if printf '%s\n' "$out" | grep -q '^FAIL'; then
		fail "missing al-lsp: a case reported FAIL instead of SKIP. Output: $out"
	fi
	pass "a missing al-lsp skips the eval case instead of reporting a wrong answer"
}

# ── a mismatched al-lsp on PATH skips the eval case by name ─────────
scenario_mismatched_al_lsp_eval() {
	local fake_bin="$work/fake-bin-mismatch" fake_lsp_dir="$work/fake-lsp-path" \
		case_file="$work/scratch-mismatch-case.json" out rc
	rm -rf "$fake_bin" "$fake_lsp_dir"
	mkdir -p "$fake_bin" "$fake_lsp_dir"
	write_fake_al_explorer "$fake_bin/al-explorer"

	cat >"$fake_lsp_dir/al-lsp" <<'SH'
#!/bin/sh
if [ "${1-}" = "--version" ]; then
	printf 'al-lsp 0.0.1\n'
	exit 0
fi
exit 1
SH
	chmod +x "$fake_lsp_dir/al-lsp"

	cat >"$case_file" <<'JSON'
{
  "id": "scratch-mismatched-al-lsp",
  "question": "scratch case for the mismatched al-lsp regression test",
  "skill": "al-bc:bc-object-id-allocator",
  "fixture": "crates/al-test-harness/data/test_al_project",
  "overlay": null,
  "checks": [
    {
      "args": ["--compact", "free-ids", "--kind", "table"],
      "jq": ".nextFree",
      "expect_exact": "50101"
    }
  ]
}
JSON

	out="$(PATH="$fake_lsp_dir:$test_path" AL_EXPLORER_BIN="$fake_bin/al-explorer" \
		bash "$eval_runner" "$case_file" 2>&1)" && rc=0 || rc=$?
	printf '%s\n' "$out" | grep -qE '^SKIP  scratch-mismatched-al-lsp -- The only al-lsp available is .*0\.0\.1' ||
		fail "mismatched al-lsp: expected an upfront SKIP naming the version mismatch (exit $rc). Output: $out"
	if printf '%s\n' "$out" | grep -q '^FAIL'; then
		fail "mismatched al-lsp: a case reported FAIL instead of SKIP. Output: $out"
	fi
	pass "a mismatched al-lsp on PATH skips the eval case instead of reporting a wrong answer"
}

# ── al-bin.sh --resolve finds the default data directory ────────────
# CLAUDE_PLUGIN_DATA unset: step 4 of al-bin.sh uses $HOME's default directory.
# --resolve prints it, and prints nothing with exit 127 when no install exists.
scenario_resolve_default_data_dir() {
	local home="$work/home-default" bin_dir="$work/home-default/.claude/plugins/data/al-bc/bin" out rc
	rm -rf "$home"
	mkdir -p "$bin_dir"
	printf '#!/bin/sh\nexit 0\n' >"$bin_dir/al-explorer"
	printf '#!/bin/sh\nexit 0\n' >"$bin_dir/al-lsp"
	chmod +x "$bin_dir/al-explorer" "$bin_dir/al-lsp"

	out="$(env -u CLAUDE_PLUGIN_DATA -u AL_BIN_DIR -u CLAUDE_PLUGIN_ROOT \
		HOME="$home" PATH="$test_path" bash "$bin_script" --resolve 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "resolve default: al-bin.sh --resolve exited $rc, expected 0. Output: $out"
	[ "$out" = "$bin_dir" ] || fail "resolve default: al-bin.sh --resolve printed '$out', expected '$bin_dir'"

	out="$(env -u CLAUDE_PLUGIN_DATA -u AL_BIN_DIR -u CLAUDE_PLUGIN_ROOT \
		HOME="$work/home-empty" PATH="$test_path" bash "$bin_script" --resolve 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 127 ] || fail "resolve none: al-bin.sh --resolve exited $rc with nothing installed, expected 127. Output: $out"
	[ -z "$out" ] || fail "resolve none: al-bin.sh --resolve printed output with nothing installed: $out"
	pass "al-bin.sh --resolve prints the default data directory, and nothing when none exists"
}

# ── an install in AL_BIN_DIR needs no download ──────────────────────
# al-bin.sh --resolve finds the install in AL_BIN_DIR, so al-fetch-release.sh
# exits at step 1 with nothing on stdout and no request to the server. The
# listing is pinned, so a script that did not stop there would make a request.
scenario_resolved_by_bin_dir() {
	local stubs="$work/stubs-bin-dir" data="$work/data-bin-dir" pin out err rc before
	rm -rf "$stubs" "$data"
	mkdir -p "$stubs"
	printf '#!/bin/sh\nexit 0\n' >"$stubs/al-explorer"
	printf '#!/bin/sh\nexit 0\n' >"$stubs/al-lsp"
	chmod +x "$stubs/al-explorer" "$stubs/al-lsp"
	serve_release "$work/stage-bin-dir" resolved
	pin="$(sha256_of "$serve_dir/binary-checksums.txt")"
	before="$(request_count)"

	out="$(env PATH="$test_path" AL_BIN_DIR="$stubs" CLAUDE_PLUGIN_DATA="$data" \
		AL_RELEASE_BASE_URL="$base_url" AL_ALLOW_INSECURE_RELEASE_URL=1 \
		AL_PIN_CHECKSUMS_SHA256="$pin" bash "$fetch_script" 2>"$work/bin-dir.err")" && rc=0 || rc=$?
	err="$(cat "$work/bin-dir.err")"
	[ "$rc" -eq 0 ] || fail "AL_BIN_DIR: al-fetch-release.sh exited $rc, its contract is always 0. Stderr: $err"
	[ -z "$out" ] || fail "AL_BIN_DIR: a complete install was reported on stdout: $out"
	[ "$(request_count)" = "$before" ] ||
		fail "AL_BIN_DIR: the server was asked for a file although AL_BIN_DIR holds both binaries"
	[ ! -d "$data/bin" ] || fail "AL_BIN_DIR: something was installed into $data/bin"
	pass "a complete install in AL_BIN_DIR is found by al-bin.sh, so nothing is downloaded"
}

# ── an archive with mode 0644 binaries installs them executable ─────
# have_pair tests -x, so the chmod has to run before it. A verified archive
# whose al-explorer and al-lsp are mode 0644 must still be installed.
scenario_archive_mode_0644() {
	local stage="$work/stage-mode" data="$work/data-mode" out rc
	rm -rf "$stage" "$data"
	mkdir -p "$stage"
	printf '#!/bin/sh\necho "explorer mode"\n' >"$stage/al-explorer"
	printf '#!/bin/sh\necho "lsp mode"\n' >"$stage/al-lsp"
	chmod 0644 "$stage/al-explorer" "$stage/al-lsp"
	(cd "$stage" && tar -czf "$serve_dir/$asset_name" al-explorer al-lsp)
	{
		printf '%s  %s/al-explorer\n' "$(sha256_of "$stage/al-explorer")" "$asset_name"
		printf '%s  %s/al-lsp\n' "$(sha256_of "$stage/al-lsp")" "$asset_name"
	} >"$serve_dir/binary-checksums.txt"

	out="$(run_fetch "$data" 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "mode 0644: al-fetch-release.sh exited $rc, its contract is always 0. Output: $out"
	printf '%s\n' "$out" | grep -qF "installed al-lsp and al-explorer" ||
		fail "mode 0644: expected the install to be reported. Output: $out"
	if [ ! -x "$data/bin/al-explorer" ] || [ ! -x "$data/bin/al-lsp" ]; then
		fail "mode 0644: al-explorer or al-lsp is not executable in $data/bin. Output: $out"
	fi
	[ "$("$data/bin/al-lsp")" = "lsp mode" ] ||
		fail "mode 0644: the installed al-lsp did not run. Output: $out"
	pass "an archive whose al-lsp and al-explorer are mode 0644 installs both executable"
}

# ── al-bin.sh prefers target/editor to target/release ───────────────
# make install builds the editor profile, so a checkout holding both pairs
# resolves to the editor one.
scenario_editor_before_release() {
	local checkout="$work/checkout-order" dir out rc
	rm -rf "$checkout"
	mkdir -p "$checkout/plugin" "$checkout/target/release" "$checkout/target/editor"
	for dir in "$checkout/target/release" "$checkout/target/editor"; do
		printf '#!/bin/sh\nexit 0\n' >"$dir/al-explorer"
		printf '#!/bin/sh\nexit 0\n' >"$dir/al-lsp"
		chmod 755 "$dir/al-explorer" "$dir/al-lsp"
	done

	out="$(env -u AL_BIN_DIR -u CARGO_TARGET_DIR CLAUDE_PLUGIN_ROOT="$checkout/plugin" \
		PATH="$test_path" bash "$bin_script" --resolve 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "editor before release: al-bin.sh --resolve exited $rc, expected 0. Output: $out"
	[ "$out" = "$checkout/target/editor" ] ||
		fail "editor before release: al-bin.sh --resolve printed '$out', expected '$checkout/target/editor'"
	pass "al-bin.sh --resolve prefers target/editor to target/release in one checkout"
}

# ── CARGO_TARGET_DIR is searched before the checkout ────────────────
# The Makefile builds into CARGO_TARGET_DIR when it is set, so a complete pair
# there wins over a target/release pair in the checkout.
scenario_cargo_target_dir() {
	local checkout="$work/checkout-ctd" ctd="$work/ctd" dir out rc
	rm -rf "$checkout" "$ctd"
	mkdir -p "$checkout/plugin" "$checkout/target/release" "$ctd/editor"
	for dir in "$checkout/target/release" "$ctd/editor"; do
		printf '#!/bin/sh\nexit 0\n' >"$dir/al-explorer"
		printf '#!/bin/sh\nexit 0\n' >"$dir/al-lsp"
		chmod 755 "$dir/al-explorer" "$dir/al-lsp"
	done

	out="$(env -u AL_BIN_DIR CARGO_TARGET_DIR="$ctd" CLAUDE_PLUGIN_ROOT="$checkout/plugin" \
		PATH="$test_path" bash "$bin_script" --resolve 2>&1)" && rc=0 || rc=$?
	[ "$rc" -eq 0 ] || fail "CARGO_TARGET_DIR: al-bin.sh --resolve exited $rc, expected 0. Output: $out"
	[ "$out" = "$ctd/editor" ] ||
		fail "CARGO_TARGET_DIR: al-bin.sh --resolve printed '$out', expected '$ctd/editor'"
	pass "a complete pair under CARGO_TARGET_DIR is found before target/release in the checkout"
}

scenario_managed_upgrade
scenario_failed_repair
scenario_symlink_member
scenario_directory_member
scenario_failed_install_step
scenario_missing_listed_file
scenario_unpinned_listing
scenario_shipped_pin
scenario_interrupted_install
scenario_concurrent_installs
scenario_replaced_release
scenario_missing_al_lsp_eval
scenario_mismatched_al_lsp_eval
scenario_resolve_default_data_dir
scenario_resolved_by_bin_dir
scenario_archive_mode_0644
scenario_editor_before_release
scenario_cargo_target_dir

printf 'al-fetch-release-test: all scenarios passed\n'
