#!/usr/bin/env bash
# Runs cargo-deny with deny.toml over every Cargo.lock a release is built from.
#
#   scripts/check-dependency-policy.sh
#
# An advisory can be published after the CI run of a commit has passed, so
# release.yml runs this again when a tag is pushed. The workspace gets the full
# policy. The grammar crate and its generator have their own dependency graphs
# outside the workspace and get the advisory check.
#
# Exit codes: 0 every graph passes, 1 a graph fails, 3 cargo-deny is missing.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

if ! command -v cargo-deny >/dev/null 2>&1; then
    echo "check-dependency-policy: cargo-deny is not on PATH. Install it with: cargo install cargo-deny --locked" >&2
    exit 3
fi

failed=()

check() {
    local manifest="$1"
    shift
    echo "--- ${manifest} ---"
    cargo deny --manifest-path "${manifest}" "$@" || failed+=("${manifest}")
}

check Cargo.toml --workspace check
# These two graphs have no zbus, so its exceptions in deny.toml match nothing
# there.
check tree-sitter-al/Cargo.toml check --allow advisory-not-detected advisories
check tree-sitter-al/generator/Cargo.toml check --allow advisory-not-detected advisories

if [ "${#failed[@]}" -gt 0 ]; then
    echo "check-dependency-policy: the policy fails for ${failed[*]}. Update the named crates, or add an exception with its reason to deny.toml." >&2
    exit 1
fi
echo "check-dependency-policy: every dependency graph passes."
