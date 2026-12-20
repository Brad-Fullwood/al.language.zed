#!/usr/bin/env bash
#
# Called from the SessionStart hook (al-session-context.sh) to install or
# refresh the managed pair when no external installation takes precedence.
# Downloads the release's binary-checksums.txt,
# checks its SHA-256 against the digest pinned below beside the release tag,
# then downloads the platform release archive, verifies every file it
# contains against that listing, and only then installs it. Nothing reaches
# the install directory before its digest matches.
#
# A message always goes to stderr. When there is something the calling
# session should know (installed, or refused for an actionable reason), the
# same message also goes to stdout, which al-session-context.sh folds into
# its SessionStart context; "already have both binaries" stays on stderr
# only, so a normal session with no work to do adds nothing to the model's
# context.
#
# This script always exits 0. A session starting must not fail because a
# download did or did not happen; scripts/al-bin.sh still refuses clearly,
# with installation instructions, when a skill or the MCP server actually
# tries to run a binary that was never installed.
#
# Testing hooks (not for normal use):
#   AL_RELEASE_BASE_URL          override the base URL archives are fetched
#                                 from, for pointing at a local test server.
#   AL_ALLOW_INSECURE_RELEASE_URL=1
#                                 required in addition to the above to allow
#                                 a non-https base URL. Without it a non-https
#                                 URL is refused before any request is made.
#   AL_SKIP_FETCH_RELEASE=1      skip this script entirely, no network call.

set -uo pipefail

REPO="Brad-Fullwood/al.language.zed"
BINARY_CHECKSUMS_ASSET="binary-checksums.txt"

# The release this script trusts, not whatever GitHub calls "latest" today: the
# version this plugin ships with. scripts/check-release-hygiene.sh ties
# AL_RELEASE_TAG to extension.toml. Set AL_PIN_RELEASE_TAG together with
# AL_PIN_CHECKSUMS_SHA256 below to trust another release.
AL_RELEASE_TAG="v0.5.4"
AL_PIN_RELEASE_TAG="${AL_PIN_RELEASE_TAG:-$AL_RELEASE_TAG}"

# The SHA-256 of the binary-checksums.txt that AL_PIN_RELEASE_TAG published.
# A tag names a release, and anyone with write access to the repository can
# upload the release's assets again or move the tag, so the tag alone pins no
# bytes. This digest pins the listing, and the listing pins every file in the
# archive. A listing whose digest differs is refused before the archive is
# fetched.
#
# The pin can only be filled after the tag's release exists, so it names the
# tag it belongs to. When AL_RELEASE_TAG moves to a new version and the pin
# still names the old tag, automatic download is off until a later commit pins
# the new listing. To pin a release:
#
#   gh release download <tag> --repo Brad-Fullwood/al.language.zed \
#     --pattern binary-checksums.txt --dir /tmp/al-pin
#   gh attestation verify /tmp/al-pin/binary-checksums.txt \
#     --repo Brad-Fullwood/al.language.zed
#   sha256sum /tmp/al-pin/binary-checksums.txt
#
# The attestation step checks that the file came out of release.yml, which
# attests every name in checksums.txt, binary-checksums.txt included. The
# v0.5.4 listing below was checked that way: its attestation names
# release.yml at refs/tags/v0.5.4 and commit cc7df614. Set
# AL_PIN_RELEASE_TAG and AL_PIN_CHECKSUMS_SHA256 together to trust another
# release: a tag override needs the digest of that tag's listing.
AL_SHIPPED_PIN_TAG="v0.5.4"
AL_SHIPPED_PIN_SHA256="e572f40ade0cb526e5d41d1b1b07ebb8ee946b9ac81f0000c1bd17c9ac214bdf"
if [ -z "${AL_PIN_CHECKSUMS_SHA256:-}" ]; then
	if [ "$AL_PIN_RELEASE_TAG" = "$AL_SHIPPED_PIN_TAG" ]; then
		AL_PIN_CHECKSUMS_SHA256="$AL_SHIPPED_PIN_SHA256"
	else
		AL_PIN_CHECKSUMS_SHA256="unset"
	fi
fi

log() {
	printf 'al-fetch-release: %s\n' "$1" >&2
}

# Like log, but also on stdout: the caller reads only stdout, so only a
# report() line reaches the session's context.
report() {
	log "$1"
	printf '%s\n' "$1"
}

if [ "${AL_SKIP_FETCH_RELEASE:-}" = "1" ]; then
	log "skipped (AL_SKIP_FETCH_RELEASE=1)"
	exit 0
fi

data_dir="${CLAUDE_PLUGIN_DATA:-$HOME/.claude/plugins/data/al-bc}"
bin_dir="$data_dir/bin"

have_pair() {
	[ ! -e "$1/.al-rejected" ] && [ -x "$1/al-explorer" ] && [ -x "$1/al-lsp" ]
}

# The install advice puts bin on PATH. Compare directory identity so a
# relative path or symlink to that cache cannot suppress later upgrades.
if resolved="$("$(dirname "$0")/al-bin.sh" --resolve)" &&
	{ [ -L "$bin_dir" ] || ! [ "$resolved" -ef "$bin_dir" ]; }; then
	log "al-explorer and al-lsp are already available; nothing to download"
	exit 0
fi

# 2. Platform triple. Matches the artifact_name values in
# .github/workflows/release.yml and the asset names al-bin.sh already tells
# people to download by hand.
plat_os=""
case "$(uname -s)" in
Linux) plat_os="linux" ;;
Darwin) plat_os="macos" ;;
*)
	report "no automatic download for this platform ($(uname -s)); install al-lsp and al-explorer by hand, or set AL_BIN_DIR (see al-bin.sh's message for how)"
	exit 0
	;;
esac

plat_arch=""
case "$(uname -m)" in
x86_64 | amd64) plat_arch="x86_64" ;;
arm64 | aarch64) plat_arch="aarch64" ;;
*)
	report "no automatic download for this architecture ($(uname -m)); install al-lsp and al-explorer by hand, or set AL_BIN_DIR"
	exit 0
	;;
esac

asset_name="al-${plat_os}-${plat_arch}.tar.gz"

sha256_of() {
	if command -v sha256sum >/dev/null 2>&1; then
		sha256sum "$1" | cut -d' ' -f1
	elif command -v shasum >/dev/null 2>&1; then
		shasum -a 256 "$1" | cut -d' ' -f1
	else
		return 1
	fi
}

# Read a sha256sum-style listing (line = "<64-hex-digest>  <name>", an
# optional leading "*" on the name for binary mode) and print "<digest> <name>"
# for each well formed line, mirroring expected_sha256() in src/lib.rs.
listing_entries() {
	local listing="$1" digest_line line_digest line_rest
	while IFS= read -r digest_line || [ -n "$digest_line" ]; do
		line_digest="${digest_line%%[[:space:]]*}"
		line_rest="${digest_line#"$line_digest"}"
		while :; do
			case "$line_rest" in
			[[:blank:]]*) line_rest="${line_rest#?}" ;;
			"*"*) line_rest="${line_rest#\*}" ;;
			*) break ;;
			esac
		done
		case "$line_digest" in
		*[!0-9a-f]*) continue ;;
		esac
		if [ "${#line_digest}" -eq 64 ] && [ -n "$line_rest" ]; then
			printf '%s %s\n' "$line_digest" "$line_rest"
		fi
	done <"$listing"
}

# Print the listing's digest for the exact name given.
expected_digest() {
	local listing="$1" key="$2" entry_digest entry_name
	while IFS=' ' read -r entry_digest entry_name; do
		if [ "$entry_name" = "$key" ]; then
			printf '%s\n' "$entry_digest"
			return 0
		fi
	done < <(listing_entries "$listing")
	return 1
}

fetch() {
	# $1 = url, $2 = destination file.
	curl --fail --silent --show-error --location \
		--proto "=$proto" --proto-redir "=$proto" \
		--connect-timeout 10 --max-time 120 --max-filesize 209715200 \
		-o "$2" "$1"
}

pin_ok=0
case "$AL_PIN_CHECKSUMS_SHA256" in
*[!0-9a-f]*) ;;
*) [ "${#AL_PIN_CHECKSUMS_SHA256}" -eq 64 ] && pin_ok=1 ;;
esac
if [ "$pin_ok" -ne 1 ]; then
	report "automatic download is off in this plugin version: no $BINARY_CHECKSUMS_ASSET digest is pinned for release $AL_PIN_RELEASE_TAG. Install the tools from source: clone https://github.com/Brad-Fullwood/al.language.zed and run \`make install\` (README, Installation). Nothing was downloaded"
	exit 0
fi

# Name the failed step instead of reporting an install that never finished.
install_step() {
	# $1 = what this step does, for the refusal message. Remaining args = the
	# command.
	local doing="$1"
	shift
	if ! "$@"; then
		report "could not $doing. Nothing was installed"
		exit 0
	fi
}

install_step "create $data_dir" mkdir -p "$data_dir"

# Serialize the cache check and download so a waiting session can reuse
# the completed install. The lock is flock(2)
# on bin.lock through file descriptor 9, taken by flock(1) on Linux and by
# perl on macOS, which ships no flock(1). The kernel drops it when this
# process ends, however it ends, so a killed run leaves no lock to take over.
lock_file="$data_dir/bin.lock"
lock_wait=60
if ! { exec 9>>"$lock_file"; } 2>/dev/null; then
	report "could not open the install lock $lock_file. Nothing was installed"
	exit 0
fi
lock_tool=""
if command -v flock >/dev/null 2>&1; then
	lock_tool="flock"
	flock -w "$lock_wait" 9 && lock_rc=0 || lock_rc=$?
elif command -v perl >/dev/null 2>&1; then
	lock_tool="perl"
	perl -MFcntl=:flock -e '
		open(my $fh, ">&=", 9) or exit 2;
		$SIG{ALRM} = sub { exit 1 };
		alarm shift;
		flock($fh, LOCK_EX) or exit 1;
		exit 0;
	' "$lock_wait" && lock_rc=0 || lock_rc=$?
fi
if [ -z "$lock_tool" ]; then
	report "neither flock nor perl is on PATH, so the install lock that keeps two sessions apart cannot be taken. Nothing was installed. Install util-linux (flock) or perl, or install al-lsp and al-explorer by hand"
	exit 0
elif [ "$lock_rc" -ne 0 ]; then
	report "another session held the install lock $lock_file for more than $lock_wait seconds. Nothing was installed by this one"
	exit 0
fi

# An interrupted two-rename swap may leave the previous pair only in
# bin.old. Recover it before even trying the network.
if [ ! -e "$bin_dir" ] && [ ! -L "$bin_dir" ] && have_pair "$bin_dir.old"; then
	install_step "restore $bin_dir.old" mv "$bin_dir.old" "$bin_dir"
fi

# A stamp alone cannot detect a damaged binary or missing bridge dependency.
# Authenticate the saved listing first, then check this platform in one
# sha256sum/shasum invocation. Reject symlinks and unlisted files too.
cache_matches() (
	cd "$bin_dir" || return 1
	have_pair . || return 1
	[ -f .al-checksums ] && [ ! -L .al-checksums ] || return 1
	[ "$(sha256_of .al-checksums)" = "$1" ] || return 1
	local unexpected listed actual
	unexpected="$(find . ! -type f ! -type d)" || return 1
	[ -z "$unexpected" ] || return 1
	listed="$(listing_entries .al-checksums | awk -v prefix="$asset_name/" '
		{
			digest = $1
			sub(/^[^ ]+ /, "")
			if (index($0, prefix) == 1)
				print digest "  " substr($0, length(prefix) + 1)
		}
	')" || return 1
	actual="$(find . -type f ! -path './.al-pin' ! -path './.al-checksums' | sed 's|^\./||' | LC_ALL=C sort)" || return 1
	[ "$actual" = "$(printf '%s\n' "$listed" | cut -d' ' -f3- | LC_ALL=C sort)" ] || return 1
	if command -v sha256sum >/dev/null 2>&1; then
		sha256sum -c - <<<"$listed"
	else
		shasum -a 256 -c - <<<"$listed"
	fi
)

# Verify even the previous generation before relying on it as a fallback.
# A release that passed this check stays available through a failed upgrade.
# The resolver also finds bin via PATH, so move a rejected generation out
# of that directory under the install lock *before* any network attempt.
if [ -e "$bin_dir/.al-pin" ] || [ -L "$bin_dir/.al-pin" ] ||
	[ -e "$bin_dir/.al-checksums" ] || [ -L "$bin_dir/.al-checksums" ]; then
	if [ -f "$bin_dir/.al-pin" ] && [ ! -L "$bin_dir/.al-pin" ] &&
		IFS=' ' read -r installed_digest installed_tag <"$bin_dir/.al-pin" &&
		[[ "$installed_digest" =~ ^[a-f0-9]{64}$ ]] && [ -n "$installed_tag" ] &&
		cache_matches "$installed_digest" >/dev/null 2>&1; then
		if [ "$installed_tag" = "$AL_PIN_RELEASE_TAG" ]; then
			if [ "$installed_digest" != "$AL_PIN_CHECKSUMS_SHA256" ]; then
				report "refusing to replace release $installed_tag with a different listing digest for the same tag. Nothing was downloaded"
				exit 0
			fi
			log "verified $AL_PIN_RELEASE_TAG in $bin_dir; nothing to download"
			exit 0
		fi
	else
		if ! rejected="$(mktemp -d "$data_dir/rejected.XXXXXXXX")" ||
			! mv "$bin_dir" "$rejected/bin"; then
			# A failed rename must not let the resolver run this pair.
			if ! mkdir -p "$bin_dir/.al-rejected"; then
				report "could not isolate or mark damaged tools at $bin_dir. Remove it from PATH and check its permissions"
				exit 0
			fi
			report "disabled damaged tools at $bin_dir. Check its permissions before retrying"
			exit 0
		fi
		log "moved damaged tools to $rejected/bin"
	fi
fi

# 3. https only, unless a test explicitly opts into a local http server.
base_url="${AL_RELEASE_BASE_URL:-https://github.com/$REPO/releases/download/$AL_PIN_RELEASE_TAG}"
proto="https"
case "$base_url" in
https://*) ;;
*)
	if [ "${AL_ALLOW_INSECURE_RELEASE_URL:-}" != "1" ]; then
		report "refusing to fetch a release from a non-https URL ($base_url); nothing was downloaded"
		exit 0
	fi
	log "AL_ALLOW_INSECURE_RELEASE_URL=1 is set; allowing a non-https URL for testing ($base_url)"
	proto="https,http"
	;;
esac

if ! command -v curl >/dev/null 2>&1; then
	report "no curl on PATH; cannot download al-lsp and al-explorer automatically. Install them by hand (see al-bin.sh's message)"
	exit 0
fi

if ! work_dir="$(mktemp -d "${TMPDIR:-/tmp}/al-fetch-release.XXXXXX")"; then
	report "could not create a temporary download directory. Nothing was installed"
	exit 0
fi
trap 'rm -rf "$work_dir"' EXIT

checksums_path="$work_dir/$BINARY_CHECKSUMS_ASSET"
checksums_url="$base_url/$BINARY_CHECKSUMS_ASSET"
if ! fetch "$checksums_url" "$checksums_path" || [ ! -s "$checksums_path" ]; then
	report "release $AL_PIN_RELEASE_TAG does not publish $BINARY_CHECKSUMS_ASSET ($checksums_url); refusing to install an archive with nothing to verify it against"
	exit 0
fi

listing_digest="$(sha256_of "$checksums_path")"
if [ -z "$listing_digest" ]; then
	report "no sha256sum or shasum on PATH, so $BINARY_CHECKSUMS_ASSET cannot be checked against the pin. Nothing was installed"
	exit 0
fi
if [ "$listing_digest" != "$AL_PIN_CHECKSUMS_SHA256" ]; then
	report "$BINARY_CHECKSUMS_ASSET from release $AL_PIN_RELEASE_TAG has SHA-256 $listing_digest, and al-fetch-release.sh pins $AL_PIN_CHECKSUMS_SHA256 for that tag. The listing is not the one pinned, so the archive was not downloaded and nothing was installed"
	exit 0
fi

archive_path="$work_dir/$asset_name"
archive_url="$base_url/$asset_name"
if ! fetch "$archive_url" "$archive_path"; then
	report "could not download $asset_name from release $AL_PIN_RELEASE_TAG ($archive_url). Nothing was installed"
	exit 0
fi

if ! command -v tar >/dev/null 2>&1; then
	report "no tar on PATH; cannot extract $asset_name. Install al-lsp and al-explorer by hand"
	exit 0
fi

stage_dir="$work_dir/stage"
mkdir -p "$stage_dir"
if ! tar -xzf "$archive_path" -C "$stage_dir"; then
	report "could not extract $asset_name from release $AL_PIN_RELEASE_TAG. Nothing was installed"
	exit 0
fi

# A symlink is neither a regular file nor a directory, so it is invisible to
# the `find . -type f` below and would never be hashed: a symlinked al-lsp
# would install unverified and unnoticed. Refuse the whole archive before any
# hashing starts, the same way a missing digest does further down.
bad_members="$(cd "$stage_dir" && find . ! -type f ! -type d)"
if [ -n "$bad_members" ]; then
	report "$asset_name from release $AL_PIN_RELEASE_TAG contains a member that is not a regular file or a directory. Nothing was installed"
	exit 0
fi

file_list="$work_dir/extracted-files.txt"
(cd "$stage_dir" && find . -type f | sed 's|^\./||') | LC_ALL=C sort >"$file_list"
if [ ! -s "$file_list" ]; then
	report "$asset_name from release $AL_PIN_RELEASE_TAG extracted no files. Nothing was installed"
	exit 0
fi

# Verify every extracted file before anything is made executable or moved
# into the plugin's cache directory. A file the listing does not name, or
# whose digest does not match, stops the install: nothing partial is left
# where al-bin.sh or PATH would find it.
while IFS= read -r rel; do
	key="$asset_name/$rel"
	expected="$(expected_digest "$checksums_path" "$key")"
	if [ -z "$expected" ]; then
		report "$BINARY_CHECKSUMS_ASSET from release $AL_PIN_RELEASE_TAG has no digest for $key; refusing to install anything from $asset_name"
		exit 0
	fi
	actual="$(sha256_of "$stage_dir/$rel")"
	if [ -z "$actual" ]; then
		report "no sha256sum or shasum on PATH; cannot verify $asset_name. Nothing was installed"
		exit 0
	fi
	if [ "$actual" != "$expected" ]; then
		report "checksum mismatch for $rel from $asset_name: expected $expected, got $actual. Release $AL_PIN_RELEASE_TAG's download does not match its published digest, so nothing was installed"
		exit 0
	fi
done <"$file_list"

# The loop above checks the files the archive holds. A file the listing names
# under this archive and the archive leaves out (bridge/AlBridge.dll, say)
# would leave al-lsp without its bridge, so refuse that too, as
# check_bridge_files in src/lib.rs does. Names under another archive's asset
# name belong to another platform and are skipped.
while IFS=' ' read -r _ listed_name; do
	case "$listed_name" in
	"$asset_name"/*) ;;
	*) continue ;;
	esac
	listed_rel="${listed_name#"$asset_name"/}"
	if ! grep -qxF -- "$listed_rel" "$file_list"; then
		report "$listed_name is listed in $BINARY_CHECKSUMS_ASSET but was not extracted from $asset_name of release $AL_PIN_RELEASE_TAG. Nothing was installed"
		exit 0
	fi
done < <(listing_entries "$checksums_path")

# Check the two binaries, then chmod them, before have_pair: have_pair tests -x,
# which a 0644 file fails. A directory named al-lsp or al-explorer passes the
# member scan above (a directory is a valid member type), so it is refused here.
for name in al-explorer al-lsp; do
	if [ ! -f "$stage_dir/$name" ] || [ -L "$stage_dir/$name" ]; then
		report "$asset_name from release $AL_PIN_RELEASE_TAG has $name as something other than a regular file at its root, or no $name at all. Nothing was installed"
		exit 0
	fi
done

chmod +x "$stage_dir/al-explorer" "$stage_dir/al-lsp"

if ! have_pair "$stage_dir"; then
	report "$asset_name from release $AL_PIN_RELEASE_TAG has verified digests but is missing al-explorer or al-lsp at its root. Nothing was installed"
	exit 0
fi

# Keep the pinned listing with the files it describes. The tag and digest
# move in the same rename as the executables, including on rollback.
install_step "save the verified listing" cp "$checksums_path" "$stage_dir/.al-checksums"
if ! printf '%s %s\n' "$AL_PIN_CHECKSUMS_SHA256" "$AL_PIN_RELEASE_TAG" >"$stage_dir/.al-pin"; then
	report "could not record the release pin. Nothing was installed"
	exit 0
fi

install_step "clear a stale $bin_dir.new left from an earlier attempt" rm -rf "${bin_dir:?}.new"
install_step "clear a stale $bin_dir.old left from an earlier attempt" rm -rf "${bin_dir:?}.old"
install_step "stage the verified binaries at $bin_dir.new" mv "$stage_dir" "$bin_dir.new"
# GNU mv supports an atomic exchange on recent systems. Older mv and
# macOS need two same-filesystem renames with rollback and recovery above.
if [ -d "$bin_dir" ] && mv --help 2>&1 | grep -F -- '--exchange' >/dev/null; then
	install_step "move the verified binaries into $bin_dir" mv --exchange -T "$bin_dir.new" "$bin_dir"
	rm -rf "${bin_dir:?}.new" || log "could not remove $bin_dir.new after exchange"
else
	if [ -e "$bin_dir" ] || [ -L "$bin_dir" ]; then
		install_step "move the earlier $bin_dir aside to $bin_dir.old" mv "$bin_dir" "$bin_dir.old"
	fi
	if ! mv "$bin_dir.new" "$bin_dir"; then
		if [ -e "$bin_dir.old" ] && ! [ -e "$bin_dir" ]; then
			if ! mv "$bin_dir.old" "$bin_dir"; then
				report "could not restore $bin_dir. The previous installation is in $bin_dir.old"
				exit 0
			fi
		fi
		report "could not move the verified binaries from $bin_dir.new into $bin_dir. Nothing was installed"
		exit 0
	fi
	rm -rf "${bin_dir:?}.old" || log "could not remove $bin_dir.old, the install in $bin_dir is complete"
fi

report "installed al-lsp and al-explorer $AL_PIN_RELEASE_TAG into $bin_dir, verified against $BINARY_CHECKSUMS_ASSET. Add it to PATH this session to call them directly: export PATH=\"$bin_dir:\$PATH\" (every al-bc skill and the MCP server already find it there through al-bin.sh)"
