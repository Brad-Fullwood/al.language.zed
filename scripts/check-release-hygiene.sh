#!/usr/bin/env bash
# check-release-hygiene.sh -- Release-blocking invariants.
#
# This is intentionally broader than scripts/check-repo-consistency.sh. That
# script only guards the GitHub repository slug used for binary downloads; this
# script guards the release state itself: version alignment, tag/version match,
# grammar submodule/rev alignment, generated-asset co-change, and optionally
# green CI on the exact commit being released.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

TAG_NAME=""
CHANGED_SINCE=""
REQUIRE_CI=0
CI_TIMEOUT_SECONDS="${CI_TIMEOUT_SECONDS:-6000}"
CI_POLL_SECONDS="${CI_POLL_SECONDS:-30}"
CI_WORKFLOW="${CI_WORKFLOW:-CI}"
# CI runs on push and on pull_request to main and dev. Only a push run on
# main or dev counts for a release (require-ci-success.sh). A commit that never
# reached main or dev has no such run, so CI_DISCOVERY_TIMEOUT_SECONDS bounds how
# long to wait for any run to appear. Once a run is found, CI_TIMEOUT_SECONDS
# applies to it finishing.
CI_DISCOVERY_TIMEOUT_SECONDS="${CI_DISCOVERY_TIMEOUT_SECONDS:-120}"
REGENERATE=0
FULL_REGENERATE=0
# The grammar branch that the pinned tree-sitter-al rev must be on. Checked only with --tag.
GRAMMAR_BRANCH="${GRAMMAR_BRANCH:-dev}"

usage() {
    cat <<'USAGE'
Usage:
  scripts/check-release-hygiene.sh [options]

Options:
  --tag <tag>                 Require tag to equal v<package-version> and point at HEAD.
  --changed-since <ref|auto>  Check generated-source/output co-change since ref.
                              "auto" uses the previous v* tag before --tag.
  --require-ci                Wait for a successful CI workflow run on HEAD.
  --ci-timeout-seconds <n>    Timeout for --require-ci (default: 6000).
  --regenerate                Run make grammar and fail if generated outputs change.
  --full-regenerate           Requires a pinned unpacked Microsoft AL extension
                              at AL_EXTENSION_PATH; regenerates the complete
                              grammar/data/theme output, verifies the Record
                              method catalog, and runs the pinned corpus.
  -h, --help                  Show this help.

Environment:
  GITHUB_REPOSITORY            owner/repo for --require-ci in GitHub Actions.
  GH_TOKEN or GITHUB_TOKEN     token used by gh for --require-ci.
  CI_WORKFLOW                  workflow name to require (default: CI).
  CI_DISCOVERY_TIMEOUT_SECONDS how long --require-ci waits for a FIRST run to
                                appear for the tagged commit before failing
                                fast, instead of hanging for the full
                                CI_TIMEOUT_SECONDS (default: 120). CI runs on
                                push and on pull_request to main and dev. Only
                                a push run on main or dev counts, so a commit
                                that never reached main or dev has no such run.
USAGE
}

fail() {
    echo "ERROR: $*" >&2
    exit 1
}

ok() {
    echo "OK: $*"
}

warn() {
    echo "WARNING: $*" >&2
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --tag)
            TAG_NAME="${2:-}"
            [ -n "${TAG_NAME}" ] || fail "--tag requires a value"
            shift 2
            ;;
        --changed-since)
            CHANGED_SINCE="${2:-}"
            [ -n "${CHANGED_SINCE}" ] || fail "--changed-since requires a value"
            shift 2
            ;;
        --require-ci)
            REQUIRE_CI=1
            shift
            ;;
        --ci-timeout-seconds)
            CI_TIMEOUT_SECONDS="${2:-}"
            [ -n "${CI_TIMEOUT_SECONDS}" ] || fail "--ci-timeout-seconds requires a value"
            shift 2
            ;;
        --regenerate)
            REGENERATE=1
            shift
            ;;
        --full-regenerate)
            FULL_REGENERATE=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            fail "unknown argument: $1"
            ;;
    esac
done

cd "${REPO_ROOT}"

toml_first_string() {
    local key="$1"
    local file="$2"
    awk -F'"' -v key="${key}" '
        $0 ~ "^[[:space:]]*" key "[[:space:]]*=" {
            print $2
            exit
        }
    ' "${file}"
}

package_name() {
    toml_first_string "name" "$1"
}

package_version() {
    toml_first_string "version" "$1"
}

lock_version_for() {
    local name="$1"
    awk -F'"' -v wanted="${name}" '
        $0 == "[[package]]" {
            if (pkg == wanted && version != "") {
                print version
                found = 1
                exit
            }
            pkg = ""
            version = ""
            in_pkg = 1
            next
        }
        in_pkg && /^[[:space:]]*name[[:space:]]*=/ {
            pkg = $2
            next
        }
        in_pkg && /^[[:space:]]*version[[:space:]]*=/ {
            version = $2
            next
        }
        END {
            if (!found && pkg == wanted && version != "") {
                print version
            }
        }
    ' "${2:-Cargo.lock}"
}

check_versions() {
    local extension_version root_version
    extension_version="$(package_version extension.toml)"
    root_version="$(package_version Cargo.toml)"
    [ -n "${extension_version}" ] || fail "could not parse version from extension.toml"
    [ -n "${root_version}" ] || fail "could not parse version from Cargo.toml"

    [ "${extension_version}" = "${root_version}" ] \
        || fail "extension.toml version (${extension_version}) != Cargo.toml version (${root_version})"

    # The PRODUCT version lives on the root package (zed-al), extension.toml,
    # and both shipped native binaries. The library crates (al-types,
    # al-syntax, al-bc, …) carry INDEPENDENT semver after the al-core split, so
    # they are intentionally NOT held to the product version.
    local product_toml product_name product_version product_lock
    for product_toml in crates/al-lsp/Cargo.toml crates/al-explorer/Cargo.toml; do
        [ -f "${product_toml}" ] || fail "missing product manifest ${product_toml}"
        product_name="$(package_name "${product_toml}")"
        product_version="$(package_version "${product_toml}")"
        [ -n "${product_name}" ] || fail "could not parse package name from ${product_toml}"
        [ -n "${product_version}" ] || fail "could not parse version from ${product_toml}"
        [ "${product_version}" = "${extension_version}" ] \
            || fail "${product_toml} version (${product_version}) != extension.toml version (${extension_version})"
        product_lock="$(lock_version_for "${product_name}")"
        [ -n "${product_lock}" ] || fail "Cargo.lock has no package entry for ${product_name}"
        [ "${product_lock}" = "${product_version}" ] \
            || fail "Cargo.lock ${product_name} version (${product_lock}) != ${product_toml} version (${product_version})"
    done

    # The standalone debugger downloads the native release named by its own
    # Cargo version. Its separate workspace has a separate lockfile.
    local companion=extensions/al-debugger file
    for file in "${companion}/extension.toml" "${companion}/Cargo.toml" "${companion}/Cargo.lock"; do
        [ -f "${file}" ] || fail "missing ${file}"
        if [ "${file}" = "${companion}/Cargo.lock" ]; then
            product_version="$(lock_version_for zed-al-debugger "${file}")"
        else
            product_version="$(package_version "${file}")"
        fi
        [ "${product_version}" = "${extension_version}" ] \
            || fail "${file} version (${product_version}) != extension.toml version (${extension_version})"
    done

    # The root package (zed-al) is not in the product loop above, so its lock entry is checked here.
    local root_name root_lock
    root_name="$(package_name Cargo.toml)"
    [ -n "${root_name}" ] || fail "could not parse package name from Cargo.toml"
    root_lock="$(lock_version_for "${root_name}")"
    [ -n "${root_lock}" ] || fail "Cargo.lock has no package entry for ${root_name}"
    [ "${root_lock}" = "${root_version}" ] \
        || fail "Cargo.lock ${root_name} version (${root_lock}) != Cargo.toml version (${root_version})"

    if [ -n "${TAG_NAME}" ]; then
        local tag="${TAG_NAME#refs/tags/}"
        local expected="v${extension_version}"
        [ "${tag}" = "${expected}" ] \
            || fail "release tag (${tag}) must match package version (${expected})"
        if git rev-parse -q --verify "refs/tags/${tag}" >/dev/null; then
            local tag_commit head_commit
            tag_commit="$(git rev-list -n1 "${tag}")"
            head_commit="$(git rev-parse HEAD)"
            [ "${tag_commit}" = "${head_commit}" ] \
                || fail "tag ${tag} points at ${tag_commit}, but HEAD is ${head_commit}"
        fi
    fi

    ok "versions aligned at ${extension_version}"
}

# The release status file of the current version, once written after the
# release, records the live BC contract's step counts or lists the contract as
# not run on the tag. A tree without Docs/campaign/findings has no status file.
check_live_contract_evidence() {
    local version status=""
    version="$(package_version extension.toml)"
    if [ -d Docs/campaign/findings ]; then
        status="$(find Docs/campaign/findings -maxdepth 1 -name "release-status-*-v${version}.json" | sort | tail -n 1)"
    fi
    if [ -z "${status}" ]; then
        ok "no release status file for ${version} yet"
        return 0
    fi
    bash scripts/check-live-contract-evidence.sh "${status}" "${version}" \
        || fail "${status} does not record the live BC contract result"
}

# A tagged release publishes Docs/release-notes/<tag>.md as the top of its notes
# (release.yml create-release, body_path), so the file must exist and hold text.
check_release_notes() {
    [ -n "${TAG_NAME}" ] || return 0
    local notes="Docs/release-notes/${TAG_NAME#refs/tags/}.md"
    [ -s "${notes}" ] || fail "missing ${notes}: write the release notes for this tag before tagging"
    ok "release notes ${notes} present"
}

# README, Cargo.toml and the plugin manifest say MIT. The repository root and
# each release archive carry the text, which the MIT terms ask of every copy.
check_license() {
    local workflow=".github/workflows/release.yml" staged notices="THIRD-PARTY-NOTICES.txt" allowed accepted
    [ -s LICENSE ] || fail "missing LICENSE at the repository root: README and Cargo.toml say MIT"
    [ "$(head -n 1 LICENSE)" = "MIT License" ] || fail "LICENSE does not start with 'MIT License', and Cargo.toml says license = \"MIT\""
    [ -f "${workflow}" ] || fail "missing ${workflow}"
    # shellcheck disable=SC2016 # $STAGE and $stage are text of the workflow file
    staged="$(grep -cE '^[[:space:]]*(cp LICENSE "\$STAGE/"|Copy-Item "LICENSE" \$stage)$' "${workflow}" || true)"
    [ "${staged}" -eq 2 ] || fail "${workflow} must copy LICENSE into the Unix and the Windows archive (found ${staged} of 2 copy lines)"
    ok "LICENSE present and staged into both release archives"

    # The notices file is written by scripts/gen-third-party-notices.sh. CI runs
    # that script with --check, which compares the file with Cargo.lock.
    [ -s "${notices}" ] || fail "missing ${notices}: run scripts/gen-third-party-notices.sh and commit the file"
    [ "$(head -n 1 "${notices}")" = "Third party notices for al-lsp and al-explorer" ] \
        || fail "${notices} does not start with the heading scripts/gen-third-party-notices.sh writes"
    # shellcheck disable=SC2016 # $STAGE and $stage are text of the workflow file
    staged="$(grep -cE '^[[:space:]]*(cp THIRD-PARTY-NOTICES\.txt "\$STAGE/"|Copy-Item "THIRD-PARTY-NOTICES\.txt" \$stage)$' "${workflow}" || true)"
    [ "${staged}" -eq 2 ] || fail "${workflow} must copy ${notices} into the Unix and the Windows archive (found ${staged} of 2 copy lines)"
    # A licence cargo-deny allows and cargo-about does not accept stops the
    # notices at the next dependency change, so the two lists are kept equal.
    allowed="$(awk '/^allow = \[/ { on = 1; next } on && /^\]/ { exit } on' deny.toml | sed -n 's/^[[:space:]]*"\(.*\)",[[:space:]]*$/\1/p' | LC_ALL=C sort)"
    accepted="$(awk '/^accepted = \[/ { on = 1; next } on && /^\]/ { exit } on' about.toml | sed -n 's/^[[:space:]]*"\(.*\)",[[:space:]]*$/\1/p' | LC_ALL=C sort)"
    [ -n "${allowed}" ] || fail "no licence found in the allow list of deny.toml"
    [ "${allowed}" = "${accepted}" ] || fail "the accepted list of about.toml differs from the allow list of deny.toml"
    ok "${notices} present, staged into both release archives, licence lists agree"
    # The workflow text shows the copy lines. What an archive really holds is
    # checked by scripts/check-release-archive.sh at packaging time.
    # Count only the packaging calls. The smoke tests recheck downloaded artifacts.
    staged="$(awk '/^  build-binaries:/ { active = 1; next } active && /^  [a-z]/ { exit } active' "${workflow}" |
        grep -cE '^[[:space:]]*(run: )?bash scripts/check-release-archive\.sh "' || true)"
    [ "${staged}" -eq 2 ] || fail "${workflow} must run scripts/check-release-archive.sh on the Unix and the Windows archive (found ${staged} of 2 calls)"
    ok "both release archives are checked against their digest list before upload"
}

# examples/zed-settings.jsonc tells users which schema to load. A URL that names an
# older tag loads a schema that no longer matches this release, so every tag in
# those URLs must equal the extension version.
check_example_schema_tag() {
    local expected
    expected="v$(package_version extension.toml)"
    local file="examples/zed-settings.jsonc"
    local re='raw\.githubusercontent\.com/Brad-Fullwood/al\.language\.zed/([^/"]+)/schemas/'
    [ -f "${file}" ] || fail "missing ${file}"

    local hits=() hit line_no bad=0
    # A read loop, because stock macOS /bin/bash 3.2 has no `mapfile`.
    while IFS= read -r hit; do
        hits+=("${hit}")
    done < <(grep -nE "${re}" "${file}" || true)
    if [ "${#hits[@]}" -eq 0 ]; then
        warn "no schema URLs in ${file}; nothing to check"
        return 0
    fi
    for hit in "${hits[@]}"; do
        line_no="${hit%%:*}"
        [[ "${hit}" =~ ${re} ]] || fail "could not read the schema tag at ${file}:${line_no}"
        if [ "${BASH_REMATCH[1]}" != "${expected}" ]; then
            echo "ERROR: ${file}:${line_no} uses schema tag ${BASH_REMATCH[1]}, expected ${expected}" >&2
            bad=1
        fi
    done
    [ "${bad}" -eq 0 ] || fail "example schema URLs must use ${expected} (the extension.toml version)"
    ok "example schema URLs use ${expected}"
}

# README and the release notes tell Windows users to clone the release tag, and the
# plugin scripts name the release they download. Each must name the
# extension.toml version, so a version bump cannot leave them on the old tag.
check_release_tag_text() {
    local expected file hit line_no bad=0 found
    expected="v$(package_version extension.toml)"
    for file in README.md "Docs/release-notes/${expected}.md"; do
        if [ ! -f "${file}" ]; then
            [ "${file}" != README.md ] || fail "missing README.md"
            continue
        fi
        found=0
        while IFS= read -r hit; do
            line_no="${hit%%:*}"
            found=1
            if [ "${hit#*:}" != "--branch ${expected}" ]; then
                echo "ERROR: ${file}:${line_no} gives ${hit#*:}, expected --branch ${expected}" >&2
                bad=1
            fi
        done < <(grep -noE -- '--branch v[^[:space:]`]*' "${file}" || true)
        if [ "${found}" -eq 0 ]; then
            echo "ERROR: ${file} has no 'git clone ... --branch ${expected}' for the Windows install" >&2
            bad=1
        fi
    done
    for file in plugin/scripts/al-bin.sh plugin/scripts/al-fetch-release.sh; do
        [ -f "${file}" ] || fail "missing ${file}"
        hit="$(grep -nE '^AL_RELEASE_TAG="[^"]*"$' "${file}" || true)"
        if [ "${hit}" != "${hit%%$'\n'*}" ] || [ "${hit#*:}" != "AL_RELEASE_TAG=\"${expected}\"" ]; then
            echo "ERROR: ${file} must set AL_RELEASE_TAG=\"${expected}\" once, found: ${hit:-nothing}" >&2
            bad=1
        fi
    done
    [ "${bad}" -eq 0 ] || fail "the release tag in the install text and the plugin scripts must be ${expected} (the extension.toml version)"
    ok "install text and plugin scripts name ${expected}"
}

check_submodule_and_grammar_rev() {
    [ -d tree-sitter-al ] || fail "tree-sitter-al submodule directory is missing"

    local status line prefix
    status="$(git submodule status --recursive)"
    [ -n "${status}" ] || fail "git submodule status returned no submodules"
    while IFS= read -r line; do
        [ -n "${line}" ] || continue
        prefix="${line:0:1}"
        case "${prefix}" in
            " ")
                ;;
            "+")
                fail "submodule is checked out at a different commit than the superproject gitlink: ${line}"
                ;;
            "-")
                fail "submodule is not initialized: ${line}"
                ;;
            "U")
                fail "submodule has merge conflicts: ${line}"
                ;;
            *)
                fail "unexpected submodule status prefix '${prefix}': ${line}"
                ;;
        esac
    done <<< "${status}"

    local gitlink sub_head manifest_rev
    gitlink="$(git ls-files -s tree-sitter-al | awk '{print $2}')"
    [ -n "${gitlink}" ] || fail "could not read tree-sitter-al gitlink from index"
    sub_head="$(git -C tree-sitter-al rev-parse HEAD)"
    [ "${gitlink}" = "${sub_head}" ] \
        || fail "tree-sitter-al HEAD (${sub_head}) != superproject gitlink (${gitlink})"

    manifest_rev="$(awk -F'"' '
        /^\[grammars\.al\]/ { in_grammar = 1; next }
        /^\[/ { in_grammar = 0 }
        in_grammar && /^[[:space:]]*rev[[:space:]]*=/ { print $2; exit }
    ' extension.toml)"
    [ -n "${manifest_rev}" ] || fail "could not parse [grammars.al].rev from extension.toml"
    [ "${manifest_rev}" = "${gitlink}" ] \
        || fail "extension.toml [grammars.al].rev (${manifest_rev}) != tree-sitter-al gitlink (${gitlink})"

    # toml_first_string would return the [package] repository, which comes first in extension.toml.
    local manifest_repo sub_url
    manifest_repo="$(awk -F'"' '
        /^\[grammars\.al\]/ { in_grammar = 1; next }
        /^\[/ { in_grammar = 0 }
        in_grammar && /^[[:space:]]*repository[[:space:]]*=/ { print $2; exit }
    ' extension.toml)"
    [ -n "${manifest_repo}" ] || fail "could not parse [grammars.al].repository from extension.toml"
    sub_url="$(git config -f .gitmodules --get submodule.tree-sitter-al.url || true)"
    [ -n "${sub_url}" ] || fail "could not read submodule.tree-sitter-al.url from .gitmodules"
    sub_url="${sub_url%.git}"
    manifest_repo="${manifest_repo%.git}"
    [ "${sub_url}" = "${manifest_repo}" ] \
        || fail ".gitmodules tree-sitter-al url (${sub_url}) != extension.toml [grammars.al].repository (${manifest_repo}), trailing .git removed"

    # A tagged release needs the pin on the grammar's branch. Without --tag a pull request may pin
    # an unmerged grammar commit, so the same result is only a warning there.
    local merged_out merged_rc=0
    if [ -n "${TAG_NAME}" ]; then
        local fetch_args=(--quiet --no-tags)
        if [ "$(git -C tree-sitter-al rev-parse --is-shallow-repository)" = true ]; then
            fetch_args+=(--unshallow)
        fi
        git -C tree-sitter-al fetch "${fetch_args[@]}" origin \
            "+refs/heads/${GRAMMAR_BRANCH}:refs/remotes/origin/${GRAMMAR_BRANCH}" \
            || fail "could not fetch ${GRAMMAR_BRANCH} of tree-sitter-al (git's error is above)"
    fi
    merged_out="$("${SCRIPT_DIR}/check-grammar-rev-merged.sh" tree-sitter-al "${gitlink}" "${GRAMMAR_BRANCH}" 2>&1)" \
        || merged_rc=$?
    if [ "${merged_rc}" -ne 0 ]; then
        if [ -n "${TAG_NAME}" ]; then
            fail "${merged_out#ERROR: }"
        fi
        warn "${merged_out#ERROR: }"
    fi

    ok "tree-sitter-al gitlink, HEAD, and extension.toml grammar rev are aligned"
}

# Every third-party action must be referenced by a 40-hex commit SHA. A tag or
# branch ref lets the action's owner change what runs in a job that has the
# workspace checked out and, in release.yml, a GH_TOKEN in the environment.
check_actions_sha_pinned() {
    local unpinned
    unpinned="$(grep -rhoE '^[[:space:]]*(- )?uses:[[:space:]]*\S+' .github/workflows/ \
        | sed -E 's/^[[:space:]]*(- )?uses:[[:space:]]*//' \
        | grep -vE '^\./' \
        | grep -vE '@[0-9a-f]{40}$' \
        | sort -u || true)"
    if [ -n "${unpinned}" ]; then
        echo "${unpinned}" >&2
        fail "the actions above are not pinned to a 40-character commit SHA"
    fi
    ok "every workflow action is pinned to a commit SHA"
}

check_generated_files_exist() {
    local files=(
        tree-sitter-al/.tree-sitter-cli-version
        tree-sitter-al/grammar.js
        tree-sitter-al/src/grammar.json
        tree-sitter-al/src/keywords.c
        tree-sitter-al/src/scanner.c
        tree-sitter-al/src/parser.c
        tree-sitter-al/src/node-types.json
        tree-sitter-al/queries/highlights.scm
        tree-sitter-al/queries/folds.scm
        tree-sitter-al/queries/locals.scm
        tree-sitter-al/queries/textobjects.scm
        tree-sitter-al/queries/indents.scm
        tree-sitter-al/queries/brackets.scm
        tree-sitter-al/queries/outline.scm
        tree-sitter-al/data/keywords.json
        tree-sitter-al/data/token_classification.json
        tree-sitter-al/data/builtin_functions.json
        tree-sitter-al/data/runtime_enums.json
        crates/al-syntax/data/record_methods.json
        crates/al-syntax/data/property_catalog.json
        crates/al-semantic/data/builtin_types.json
        themes/bc-themes.json
    )
    local file
    for file in "${files[@]}"; do
        [ -s "${file}" ] || fail "required generated/synchronized artifact is missing or empty: ${file}"
    done
    grep -Eq "AUTO-GENERATED|automatically generated" tree-sitter-al/grammar.js \
        || fail "tree-sitter-al/grammar.js is missing its generated-file marker"
    grep -q "@generated by tree-sitter" tree-sitter-al/src/parser.c \
        || fail "tree-sitter-al/src/parser.c is missing its tree-sitter generated marker"
    grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' tree-sitter-al/.tree-sitter-cli-version \
        || fail "tree-sitter-al/.tree-sitter-cli-version is not an exact semantic version"
    [ -x tree-sitter-al/tests/check_cli_version.sh ] \
        || fail "tree-sitter-al/tests/check_cli_version.sh is missing or not executable"
    ok "generated/synchronized artifacts are present"
}

show_generated_drift() {
    local paths=(languages/al themes/bc-themes.json crates/al-syntax/data/record_methods.json
        crates/al-syntax/data/property_catalog.json crates/al-semantic/data/builtin_types.json)
    git status --short -- "${paths[@]}"
    git diff --stat -- "${paths[@]}"
    git -C tree-sitter-al status --short -- grammar.js src queries data
    git -C tree-sitter-al diff --stat -- grammar.js src queries data
}

previous_tag_before() {
    local current="${1#refs/tags/}"
    git tag --sort=-v:refname --merged HEAD --list 'v*' \
        | grep -vxF "${current}" \
        | head -n1
}

path_matches() {
    local path="$1"
    shift
    local pattern
    for pattern in "$@"; do
        # shellcheck disable=SC2053 # RHS is intentionally a glob pattern.
        if [[ "${path}" == ${pattern} ]]; then
            return 0
        fi
    done
    return 1
}

collect_changed_files() {
    local base="$1"
    git diff --name-only "${base}..HEAD" --

    local old_sub new_sub
    old_sub="$(git ls-tree "${base}" tree-sitter-al 2>/dev/null | awk '{print $3}')"
    new_sub="$(git ls-files -s tree-sitter-al | awk '{print $2}')"
    if [ -n "${old_sub}" ] && [ -n "${new_sub}" ] && [ "${old_sub}" != "${new_sub}" ]; then
        # A normal checkout may only have the new submodule commit. Fetching the
        # branch history lets us inspect the old gitlink for generated co-change.
        git -C tree-sitter-al fetch --quiet origin || true
        if git -C tree-sitter-al cat-file -e "${old_sub}^{commit}" 2>/dev/null \
            && git -C tree-sitter-al cat-file -e "${new_sub}^{commit}" 2>/dev/null; then
            git -C tree-sitter-al diff --name-only "${old_sub}..${new_sub}" \
                | sed 's|^|tree-sitter-al/|'
        else
            warn "could not inspect tree-sitter-al diff ${old_sub}..${new_sub}; old commit not available"
        fi
    fi
}

check_generated_cochange() {
    local base="$1"
    [ -n "${base}" ] || return 0
    git rev-parse --verify "${base}^{commit}" >/dev/null \
        || fail "changed-since ref is not available: ${base}"

    # `mapfile`/`readarray` (bash >= 4) is not available on stock macOS's
    # /bin/bash 3.2, so populate the array with a portable read loop instead.
    local changed=()
    local changed_file
    while IFS= read -r changed_file; do
        changed+=("${changed_file}")
    done < <(collect_changed_files "${base}" | sort -u)
    [ "${#changed[@]}" -gt 0 ] || {
        ok "no changed files since ${base}; generated co-change guard skipped"
        return 0
    }

    local language_generator_patterns=(
        'tree-sitter-al/generator/*'
        'tree-sitter-al/generator/**'
    )
    local language_generated_patterns=(
        'tree-sitter-al/grammar.js'
        'tree-sitter-al/src/grammar.json'
        'tree-sitter-al/src/keywords.c'
        'tree-sitter-al/src/scanner.c'
        'tree-sitter-al/src/parser.c'
        'tree-sitter-al/src/node-types.json'
        'tree-sitter-al/queries/*.scm'
        'tree-sitter-al/data/*.json'
        'languages/al/*'
        'themes/bc-themes.json'
    )

    local saw_language_generator=0
    local saw_language_generated=0
    local saw_record_generator=0
    local saw_record_generated=0
    local saw_builtin_export=0
    local file
    for file in "${changed[@]}"; do
        if path_matches "${file}" "${language_generator_patterns[@]}"; then
            saw_language_generator=1
        fi
        if path_matches "${file}" "${language_generated_patterns[@]}"; then
            saw_language_generated=1
        fi
        case "${file}" in
            crates/al-semantic/examples/export_record_methods.rs|\
            crates/al-semantic/examples/support/toolchain.rs|\
            crates/al-semantic/src/toolchain.rs) saw_record_generator=1 ;;
            crates/al-syntax/data/record_methods.json) saw_record_generated=1 ;;
            crates/al-semantic/data/builtin_types.json) saw_builtin_export=1 ;;
        esac
    done

    if [ "${saw_language_generator}" -eq 1 ] && [ "${saw_language_generated}" -eq 0 ]; then
        fail "generator inputs changed since ${base}, but no generated grammar/query/data/theme outputs changed.
Run the generator or use --regenerate locally to prove the generated artifacts are fresh."
    fi
    if [ "${saw_record_generator}" -eq 1 ] && [ "${saw_record_generated}" -eq 0 ] && [ "${saw_builtin_export}" -eq 0 ]; then
        fail "Record method generator changed since ${base} without a new Record or built-in export.
Run 'AL_TOOL_PATH=<official-extension>/bin/<platform> make record-methods property-catalog' and commit the result."
    fi
    # Moving shared exporter helpers can leave every Record method unchanged.
    # Require the actual exporter to reproduce those bytes from the companion
    # compiler export. A changed output alone is no proof of consistency either.
    if [ "${saw_record_generated}" -eq 1 ] || [ "${saw_builtin_export}" -eq 1 ]; then
        refuse_uncommitted_generated_paths crates/al-syntax/data/record_methods.json \
            crates/al-semantic/data/builtin_types.json crates/al-syntax/data/property_catalog.json
        cargo run --locked -p al-semantic --example export_record_methods -- --check-bundled \
            || fail "Record methods do not match the pinned compiler export. Regenerate with 'make record-methods property-catalog'."
    fi

    ok "generated-source/generated-output co-change guard passed since ${base}"
}

path_state_fingerprint() {
    # Hash the actual filesystem tree, including files below the
    # `tree-sitter-al` submodule. Comparing only `git status --porcelain` is
    # insufficient in a developer worktree: a generated file can be modified
    # both before and after regeneration while its status remains the same
    # single `M` line. The superproject also sees the entire dirty submodule as
    # one gitlink, so even a root `git diff` cannot observe parser-byte changes.
    #
    # The enumerated trees are generator-owned and therefore have controlled,
    # newline-free filenames.
    {
        local requested file mode
        for requested in "$@"; do
            printf 'REQUEST\0%s\0' "${requested}"
            if [ -d "${requested}" ]; then
                while IFS= read -r file; do
                    printf 'PATH\0%s\0' "${file}"
                    if [ -L "${file}" ]; then
                        printf 'SYMLINK\0%s\0' "$(readlink "${file}")"
                    else
                        mode="file"
                        [ -x "${file}" ] && mode="executable"
                        printf '%s\0' "${mode}"
                        git hash-object --no-filters "${file}"
                    fi
                done < <(
                    find "${requested}" \( -type f -o -type l \) -print \
                        | LC_ALL=C sort
                )
            elif [ -L "${requested}" ]; then
                printf 'SYMLINK\0%s\0' "$(readlink "${requested}")"
            elif [ -f "${requested}" ]; then
                mode="file"
                [ -x "${requested}" ] && mode="executable"
                printf '%s\0' "${mode}"
                git hash-object --no-filters "${requested}"
            else
                printf 'MISSING\0'
            fi
        done
    } | git hash-object --stdin
}

# A generator rewrites its outputs in place. Uncommitted edits there would be
# overwritten, and the before/after comparison could not show them.
# `git status --porcelain` also lists untracked files. The arguments are the
# paths the mode about to run can write.
refuse_uncommitted_generated_paths() {
    local dirty
    dirty="$(git status --porcelain -- "$@")"
    if [ -n "${dirty}" ]; then
        printf '%s\n' "${dirty}" >&2
        fail "uncommitted changes under $* (listed above); commit or revert them before running a generator"
    fi
}

# `make grammar` and the full regeneration write the theme file as well as the
# grammar and the language folder. The refusal runs before every other check, so
# a refused run has changed no file.
refuse_uncommitted_regeneration_outputs() {
    if [ "${REGENERATE}" -eq 1 ] || [ "${FULL_REGENERATE}" -eq 1 ]; then
        refuse_uncommitted_generated_paths languages/al tree-sitter-al themes/bc-themes.json
    fi
}

check_zed_language_generated() {
    refuse_uncommitted_generated_paths languages/al tree-sitter-al
    local before after
    before="$(path_state_fingerprint languages/al)"
    cargo run --manifest-path tree-sitter-al/generator/Cargo.toml --release --bin al-gen -- --zed-language-only
    after="$(path_state_fingerprint languages/al)"
    if [ "${before}" != "${after}" ]; then
        git status --short -- languages/al
        git diff -- languages/al
        fail "languages/al changed while running the generator. Run \`make language\` and commit the generated output."
    fi
    ok "languages/al is generated and current"
}

check_regenerate_clean() {
    [ "${REGENERATE}" -eq 1 ] || return 0
    refuse_uncommitted_generated_paths languages/al tree-sitter-al themes/bc-themes.json
    local paths=(
        tree-sitter-al/grammar.js tree-sitter-al/src tree-sitter-al/queries
        tree-sitter-al/data themes/bc-themes.json languages/al
    )
    local before after
    before="$(path_state_fingerprint "${paths[@]}")"
    make grammar
    after="$(path_state_fingerprint "${paths[@]}")"
    if [ "${before}" != "${after}" ]; then
        show_generated_drift
        fail "make grammar changed generator-owned output; commit the regenerated artifacts"
    fi
    ok "make grammar produced no generated diff"
}

check_full_regenerate_clean() {
    [ "${FULL_REGENERATE}" -eq 1 ] || return 0
    refuse_uncommitted_generated_paths languages/al tree-sitter-al themes/bc-themes.json
    [ -n "${AL_EXTENSION_PATH:-}" ] \
        || fail "--full-regenerate requires AL_EXTENSION_PATH to name a pinned unpacked Microsoft AL extension"
    [ -d "${AL_EXTENSION_PATH}" ] \
        || fail "AL_EXTENSION_PATH is not a directory: ${AL_EXTENSION_PATH}"
    command -v tree-sitter >/dev/null \
        || fail "--full-regenerate requires the tree-sitter CLI on PATH"
    command -v dotnet >/dev/null \
        || fail "--full-regenerate requires dotnet for the Microsoft Record method catalog"
    tree-sitter-al/tests/check_cli_version.sh

    # Restrict the before/after snapshot to generator-owned output. This keeps
    # the check useful in a developer worktree with unrelated edits while
    # still failing if full extraction changes a committed artifact.
    local paths=(
        tree-sitter-al/grammar.js tree-sitter-al/src tree-sitter-al/queries
        tree-sitter-al/data themes/bc-themes.json languages/al
    )
    local before after
    before="$(path_state_fingerprint "${paths[@]}")"
    # `--test` invokes the full proprietary-input generator, builds the generated
    # parser, runs focused valid/invalid fixtures, and then parses every pinned
    # external corpus repository. The ordinary repository runner deliberately
    # uses `--repo-tests-only` so it remains self-contained.
    cargo run --release --manifest-path tree-sitter-al/generator/Cargo.toml --bin al-gen -- --test
    after="$(path_state_fingerprint "${paths[@]}")"
    if [ "${before}" != "${after}" ]; then
        show_generated_drift
        fail "full grammar regeneration changed generator-owned output; commit the regenerated artifacts"
    fi

    local code_analysis_dll
    code_analysis_dll="$(
        find "${AL_EXTENSION_PATH}/bin" -type f \
            -name Microsoft.Dynamics.Nav.CodeAnalysis.dll -print -quit 2>/dev/null
    )"
    [ -n "${code_analysis_dll}" ] \
        || fail "Microsoft.Dynamics.Nav.CodeAnalysis.dll was not found below AL_EXTENSION_PATH/bin"
    AL_TOOL_PATH="$(dirname "${code_analysis_dll}")" make check-record-methods check-property-catalog

    ok "full AL-extension regeneration, compiler catalogs, and pinned external corpus produced no diff or failures"
}

if [ "${CHANGED_SINCE}" = "auto" ]; then
    [ -n "${TAG_NAME}" ] || fail "--changed-since auto requires --tag"
    CHANGED_SINCE="$(previous_tag_before "${TAG_NAME}" || true)"
    if [ -z "${CHANGED_SINCE}" ]; then
        warn "no previous v* tag found; generated co-change guard has no release baseline"
    fi
elif [ -z "${CHANGED_SINCE}" ] && [ -n "${TAG_NAME}" ]; then
    CHANGED_SINCE="$(previous_tag_before "${TAG_NAME}" || true)"
fi

refuse_uncommitted_regeneration_outputs
check_versions
check_release_notes
check_live_contract_evidence
check_example_schema_tag
check_release_tag_text
check_license
check_submodule_and_grammar_rev
check_actions_sha_pinned
check_generated_files_exist
check_zed_language_generated
check_generated_cochange "${CHANGED_SINCE}"
check_regenerate_clean
check_full_regenerate_clean
REQUIRE_CI="${REQUIRE_CI}" CI_WORKFLOW="${CI_WORKFLOW}" \
    CI_TIMEOUT_SECONDS="${CI_TIMEOUT_SECONDS}" CI_POLL_SECONDS="${CI_POLL_SECONDS}" \
    CI_DISCOVERY_TIMEOUT_SECONDS="${CI_DISCOVERY_TIMEOUT_SECONDS}" \
    "${SCRIPT_DIR}/require-ci-success.sh"

ok "release hygiene checks passed"
