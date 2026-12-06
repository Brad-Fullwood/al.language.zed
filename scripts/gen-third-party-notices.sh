#!/usr/bin/env bash
# Writes THIRD-PARTY-NOTICES.txt: the licence text of every crate that is
# linked into al-lsp and al-explorer, for every target release.yml builds.
# The release archives carry the file beside LICENSE.
#
#   scripts/gen-third-party-notices.sh           rewrite the file
#   scripts/gen-third-party-notices.sh --check   fail when the file is not current
#
# Needs cargo-about at the version below (`cargo install cargo-about --locked
# --version 0.9.3`) and the crates of Cargo.lock in the cargo registry
# (`cargo fetch --locked`). It runs offline, so the licence texts come from the
# crate sources and the same Cargo.lock gives the same file on every machine.
set -euo pipefail

CARGO_ABOUT_VERSION="0.9.3"
OUT="THIRD-PARTY-NOTICES.txt"

repo=$(cd "$(dirname "$0")/.." && pwd)
cd "$repo"

mode="write"
case "${1:-}" in
    "") ;;
    --check) mode="check" ;;
    *)
        echo "usage: $0 [--check]" >&2
        exit 2
        ;;
esac

if ! command -v cargo-about >/dev/null 2>&1; then
    echo "gen-third-party-notices: cargo-about is not on PATH. Install it with: cargo install cargo-about --locked --version ${CARGO_ABOUT_VERSION}" >&2
    exit 3
fi
have=$(cargo-about --version | awk '{ print $2 }')
if [ "$have" != "$CARGO_ABOUT_VERSION" ]; then
    echo "gen-third-party-notices: cargo-about ${have} is on PATH, and the committed file is written with ${CARGO_ABOUT_VERSION}. Another version can order or word the output differently." >&2
    exit 3
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# $1 = crate folder under crates/, the rest = extra cargo-about options.
notices_for() {
    local crate=$1
    shift
    cargo-about generate --locked --offline -c about.toml \
        -m "crates/${crate}/Cargo.toml" "$@" -o "${work}/${crate}.txt" about.hbs \
        >"${work}/${crate}.log" 2>&1 || {
        cat "${work}/${crate}.log" >&2
        echo "gen-third-party-notices: cargo-about failed for ${crate}" >&2
        exit 1
    }
}

notices_for al-lsp --features semantic
notices_for al-explorer

{
    printf '%s\n' \
        "Third party notices for al-lsp and al-explorer" \
        "" \
        "The release archives of the AL language extension for Zed hold the programs" \
        "al-lsp and al-explorer. Both are built from the crates listed below, for" \
        "Linux, macOS and Windows. Each section gives one licence text and the crates" \
        "that are distributed under it. The licence of this project is in LICENSE." \
        "" \
        "This file is written by scripts/gen-third-party-notices.sh. Do not edit it." \
        "" \
        "################################################################################" \
        "al-lsp" \
        "################################################################################"
    cat "${work}/al-lsp.txt"
    printf '%s\n' \
        "################################################################################" \
        "al-explorer" \
        "################################################################################"
    cat "${work}/al-explorer.txt"
} >"${work}/${OUT}"

if [ "$mode" = check ]; then
    if [ ! -f "$OUT" ]; then
        echo "gen-third-party-notices: ${OUT} is missing. Run scripts/gen-third-party-notices.sh and commit the file." >&2
        exit 1
    fi
    if ! diff -u "$OUT" "${work}/${OUT}" >"${work}/diff.txt"; then
        head -n 60 "${work}/diff.txt" >&2
        echo "gen-third-party-notices: ${OUT} is not current for this Cargo.lock. Run scripts/gen-third-party-notices.sh and commit the file." >&2
        exit 1
    fi
    echo "gen-third-party-notices: ${OUT} is current"
else
    cp "${work}/${OUT}" "$OUT"
    echo "gen-third-party-notices: wrote ${OUT} ($(wc -l <"$OUT" | tr -d ' ') lines)"
fi
