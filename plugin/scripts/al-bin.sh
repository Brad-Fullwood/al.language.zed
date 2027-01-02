#!/usr/bin/env bash
#
# Resolve al-explorer / al-lsp on this machine and exec the requested one.
#
#   al-bin.sh al-explorer --json search "Sales-Post"
#   al-bin.sh al-lsp mcp --project /path/to/project
#   al-bin.sh --resolve
#     Prints the directory that holds both binaries, or nothing (exit 127).
#
# Every message this script writes goes to stderr. Stdout belongs to the binary,
# because .mcp.json runs `al-bin.sh al-lsp mcp` and Claude Code reads JSON-RPC
# frames from that stream.

set -euo pipefail

REPO_URL="https://github.com/Brad-Fullwood/al.language.zed"
# The release whose archive the manual install text names: the version this
# plugin ships with. scripts/check-release-hygiene.sh ties it to extension.toml.
AL_RELEASE_TAG="v0.7.0"

log() {
	printf '%s\n' "$*" >&2
}

# Prints $1 as one shell word in single quotes, for a command the user pastes.
# Inside single quotes the shell expands nothing, so a dollar sign, a double
# quote or a space in a path stays as it is. An apostrophe is written as '\''.
sh_quote() {
	printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

usage_error() {
	log "al-bin.sh: $1"
	log "usage: al-bin.sh <al-explorer|al-lsp> [args...], or al-bin.sh --resolve"
	exit 64
}

requested="${1-}"
resolve_only=0
case "$requested" in
--resolve) resolve_only=1 ;;
al-explorer | al-lsp) shift ;;
'') usage_error "no binary named" ;;
*) usage_error "unknown binary '$requested' (expected al-explorer or al-lsp)" ;;
esac

# A candidate directory has to hold both binaries. al-explorer spawns the daemon
# by looking next to its own executable before it walks PATH
# (crates/al-protocol/src/client/mod.rs), so a directory holding only one of them
# gives the CLI and the daemon different builds.
has_pair() {
	local dir="$1" name
	[ -n "$dir" ] && [ -d "$dir" ] && [ ! -e "$dir/.al-rejected" ] || return 1
	for name in al-explorer al-lsp; do
		if [ ! -x "$dir/$name" ] && [ ! -x "$dir/$name.exe" ]; then
			return 1
		fi
	done
	return 0
}

bin_dir=""

# 1. Explicit override.
if [ -n "${AL_BIN_DIR-}" ] && has_pair "$AL_BIN_DIR"; then
	bin_dir="$AL_BIN_DIR"
fi

# 2. CARGO_TARGET_DIR. The Makefile builds into it when it is set, so it is
#    checked before the checkout walk.
if [ -z "$bin_dir" ] && [ -n "${CARGO_TARGET_DIR-}" ]; then
	for profile in editor release debug; do
		if has_pair "$CARGO_TARGET_DIR/$profile"; then
			bin_dir="$CARGO_TARGET_DIR/$profile"
			break
		fi
	done
fi

# 3. A target/ directory in an enclosing checkout of this repository, for
#    someone developing the toolchain and the plugin together. `make install`
#    builds the editor profile, so it is tried first. That makes the newest
#    contributor build win.
if [ -z "$bin_dir" ]; then
	# Absolute before the loop. A relative CLAUDE_PLUGIN_ROOT such as
	# `plugins/al-bc` walked down to "." and stayed there, because `dirname .`
	# is `.`, so the loop below never ended and the MCP server never started.
	# An unset directory leaves `search` empty, which skips the loop.
	search="${CLAUDE_PLUGIN_ROOT:-$(dirname -- "$0")/..}"
	search="$(CDPATH='' cd -- "$search" 2>/dev/null && pwd)" || search=""
	while [ -n "$search" ] && [ "$search" != "/" ]; do
		for profile in editor release debug; do
			if has_pair "$search/target/$profile"; then
				bin_dir="$search/target/$profile"
				break
			fi
		done
		[ -z "$bin_dir" ] || break
		search="$(dirname -- "$search")"
	done
fi

# 4. PATH.
if [ -z "$bin_dir" ]; then
	on_path="$(command -v al-explorer 2>/dev/null || true)"
	if [ -n "$on_path" ]; then
		candidate="$(CDPATH='' cd -- "$(dirname -- "$on_path")" && pwd)"
		if has_pair "$candidate"; then
			bin_dir="$candidate"
		fi
	fi
fi

# 5. A release archive unpacked into the plugin's data directory, which
#    survives plugin updates. With CLAUDE_PLUGIN_DATA unset it is the default
#    directory that the refusal below names.
data_bin="${CLAUDE_PLUGIN_DATA:-$HOME/.claude/plugins/data/al-bc}/bin"
if [ -z "$bin_dir" ] && has_pair "$data_bin"; then
	bin_dir="$data_bin"
fi

if [ "$resolve_only" -eq 1 ]; then
	[ -n "$bin_dir" ] || exit 127
	printf '%s\n' "$bin_dir"
	exit 0
fi

if [ -z "$bin_dir" ]; then
	log "al-bin.sh: al-explorer and al-lsp were not found."
	log ""
	log "The al-bc plugin needs both binaries in one directory. Install them one of these ways."
	log ""
	log "1. On Linux or macOS, build from a checkout (needs Rust and the .NET 8 SDK):"
	log "     git clone --recurse-submodules $REPO_URL"
	log "     cd al.language.zed"
	log "     rustup target add wasm32-wasip2"
	log "     make install"
	log "   It copies both binaries and bridge/ into ~/.local/bin, which this script finds on PATH."
	log ""
	# The asset names match the artifact_name values in .github/workflows/release.yml.
	asset=""
	sum_cmd="sha256sum"
	case "$(uname -s)-$(uname -m)" in
	Linux-x86_64 | Linux-amd64) asset="al-linux-x86_64.tar.gz" ;;
	Linux-aarch64 | Linux-arm64) asset="al-linux-aarch64.tar.gz" ;;
	Darwin-x86_64) asset="al-macos-x86_64.tar.gz" sum_cmd="shasum -a 256" ;;
	Darwin-arm64 | Darwin-aarch64) asset="al-macos-aarch64.tar.gz" sum_cmd="shasum -a 256" ;;
	MINGW*-x86_64 | MSYS*-x86_64 | CYGWIN*-x86_64) asset="al-windows-x86_64.zip" ;;
	esac
	release_url="$REPO_URL/releases/download/$AL_RELEASE_TAG"
	log "2. Check $REPO_URL/releases for the $AL_RELEASE_TAG archive and checksums.txt."
	log "   Only run these commands once both files are available. The archive includes"
	log "   al-lsp, al-explorer and the semantic bridge."
	if [ -n "$asset" ]; then
		log "     curl -fLO $release_url/$asset"
		log "     curl -fLO $release_url/checksums.txt"
		# Old shasum (Digest::SHA before 6.01) rejects --ignore-missing, so the step
		# greps out the one asset line and checks only that. The && stops the step
		# when checksums.txt has no line for the asset, whatever the checksum tool
		# does with an empty list. The check, the mkdir and the extract are one line
		# joined by &&: lines pasted as a block run one by one, so an extract on a
		# line of its own would run after a failed check.
		check_step="grep -F -e \"  $asset\" -e \" *$asset\" checksums.txt > $asset.sha256 && $sum_cmd -c $asset.sha256"
		case "$asset" in
		*.zip)
			# PowerShell reads an MSYS path such as /c/Users/me as C:\c\Users\me,
			# so it gets the Windows form of the folder.
			win_bin="$data_bin"
			if command -v cygpath >/dev/null 2>&1; then
				win_bin=$(cygpath -w "$data_bin")
			fi
			# A single quote in the path would end the PowerShell string early, so double it.
			# The whole PowerShell program is then one single quoted word for Bash.
			q="'"
			win_bin=${win_bin//$q/$q$q}
			extract_step="powershell -NoProfile -Command $(sh_quote "Expand-Archive -Force $asset '$win_bin'")"
			;;
		*) extract_step="tar -xzf $asset -C $(sh_quote "$data_bin")" ;;
		esac
		log "     $check_step && mkdir -p $(sh_quote "$data_bin") && $extract_step"
	else
		log "   No archive is published for this platform ($(uname -s) $(uname -m))."
	fi
	log "   Expected archives under $release_url/: al-linux-x86_64.tar.gz,"
	log "   al-linux-aarch64.tar.gz, al-macos-x86_64.tar.gz, al-macos-aarch64.tar.gz,"
	log "   al-windows-x86_64.zip. README, Release Process, also shows gh attestation verify."
	log ""
	log "3. Point AL_BIN_DIR at a directory that already holds both:"
	log "     export AL_BIN_DIR=/path/to/dir"
	log ""
	searched_cargo=""
	if [ -n "${CARGO_TARGET_DIR-}" ]; then
		searched_cargo="$CARGO_TARGET_DIR (editor, release, debug), "
	fi
	log "Searched: \$AL_BIN_DIR, ${searched_cargo}target/editor, target/release and target/debug above the plugin"
	log "directory, PATH, and \"$data_bin\"."
	exit 127
fi

exe="$bin_dir/$requested"
[ -x "$exe" ] || exe="$exe.exe"

exec "$exe" "$@"
