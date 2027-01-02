#!/usr/bin/env bash
# test-release-scripts.sh: tests for the release scripts that need no grammar submodule.
#
# Usage: bash scripts/test-release-scripts.sh
# Every fixture is written under one mktemp directory, which is removed on exit.

set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
t="$(mktemp -d)"
trap 'rm -rf "$t"' EXIT

# Keep the user's git config out of the fixtures.
export GIT_CONFIG_GLOBAL="$t/gitconfig" GIT_CONFIG_NOSYSTEM=1
: > "$t/gitconfig"

RC=0
OUT=""
ERR=""

pass() {
    echo "PASS: $*"
}

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

# Runs a command and keeps its exit code, stdout and stderr without stopping on a failure.
run_cmd() {
    RC=0
    "$@" >"$t/stdout" 2>"$t/stderr" || RC=$?
    OUT="$(cat "$t/stdout")"
    ERR="$(cat "$t/stderr")"
}

expect_exit() {
    local want="$1" name="$2"
    [ "${RC}" -eq "${want}" ] || fail "${name}: exit ${RC}, want ${want}. stdout: ${OUT} stderr: ${ERR}"
    pass "${name} (exit ${RC})"
}

expect_nonzero() {
    local name="$1"
    [ "${RC}" -ne 0 ] || fail "${name}: exit 0, want non-zero. stdout: ${OUT}"
    pass "${name} (exit ${RC})"
}

# expect_in <stdout|stderr> <text> <name>
expect_in() {
    local stream="$1" needle="$2" name="$3" text
    case "${stream}" in
        stdout) text="${OUT}" ;;
        stderr) text="${ERR}" ;;
        *) fail "expect_in: unknown stream ${stream}" ;;
    esac
    grep -qF -- "${needle}" <<< "${text}" \
        || fail "${name}: ${stream} does not contain '${needle}'. ${stream}: ${text}"
    pass "${name}"
}

assert_in_t() {
    case "$1" in
        "$t"/*) ;;
        *) fail "refusing to use a path outside $t: $1" ;;
    esac
}

git_fx() {
    local dir="$1"
    shift
    assert_in_t "${dir}"
    git -c user.name=t -c user.email=t@example.invalid -c commit.gpgsign=false -C "${dir}" "$@"
}

test_grammar_ancestry() {
    local helper="${REPO}/scripts/check-grammar-rev-merged.sh"
    local g="$t/grammar" a b
    mkdir -p "${g}"
    git_fx "${g}" init -q -b dev
    git_fx "${g}" remote add origin https://example.invalid/grammar.git
    git_fx "${g}" commit -q --allow-empty -m "A on dev"
    a="$(git_fx "${g}" rev-parse HEAD)"
    git_fx "${g}" checkout -q -b side
    git_fx "${g}" commit -q --allow-empty -m "B on a side branch"
    b="$(git_fx "${g}" rev-parse HEAD)"
    git_fx "${g}" update-ref refs/remotes/origin/dev "${a}"

    run_cmd bash "${helper}" "${g}" "${a}" dev
    expect_exit 0 "grammar ancestry: rev on dev exits 0"

    run_cmd bash "${helper}" "${g}" "${b}" dev
    expect_exit 1 "grammar ancestry: rev on a side branch exits 1"
    expect_in stderr "is not on dev" "grammar ancestry: unmerged rev message names the branch"

    run_cmd bash "${helper}" "${g}" "${a}" main
    expect_exit 2 "grammar ancestry: missing origin/main exits 2"

    run_cmd bash "${helper}" "${g}" 0000000000000000000000000000000000000001 dev
    expect_exit 1 "grammar ancestry: rev the clone does not have exits 1"

    run_cmd bash "${helper}" "${g}" "${a}"
    expect_exit 2 "grammar ancestry: missing branch argument exits 2"
}

test_glibc_floor() {
    local floor="${REPO}/scripts/check-glibc-floor.sh"
    local text="$t/not-an-elf.txt"
    if [ "$(uname -s)" != Linux ] || ! command -v readelf >/dev/null 2>&1; then
        echo "NOTE: glibc floor tests skipped. They need Linux and readelf. uname -s is $(uname -s)."
        return 0
    fi

    run_cmd bash "${floor}" 99.0 /bin/true
    expect_exit 0 "glibc floor: floor 99.0 accepts /bin/true"
    expect_in stdout "highest GLIBC_" "glibc floor: prints the highest GLIBC_ version"

    run_cmd bash "${floor}" 2.0 /bin/true
    expect_exit 1 "glibc floor: floor 2.0 rejects /bin/true"

    run_cmd bash "${floor}" 2.x /bin/true
    expect_exit 2 "glibc floor: malformed floor 2.x exits 2"

    printf 'not an ELF file\n' > "${text}"
    run_cmd bash "${floor}" 99.0 "${text}"
    expect_exit 2 "glibc floor: text file exits 2"
}

# Copies the files check_versions, check_example_schema_tag and check_release_tag_text read,
# then commits them. The release notes are left out, test_release_notes adds them.
# The fixture has no tree-sitter-al submodule, so the script stops at the submodule check.
make_hygiene_fixture() {
    local dir="$1" f
    assert_in_t "${dir}"
    mkdir -p "${dir}/scripts" "${dir}/examples" "${dir}/crates/al-lsp" "${dir}/crates/al-explorer" "${dir}/plugin/scripts" "${dir}/.github/workflows"
    mkdir -p "${dir}/extensions/al-debugger"
    for f in extensions/al-debugger/{Cargo.toml,Cargo.lock,extension.toml} \
        scripts/check-release-hygiene.sh scripts/require-ci-success.sh Cargo.toml Cargo.lock extension.toml \
        examples/zed-settings.jsonc crates/al-lsp/Cargo.toml crates/al-explorer/Cargo.toml README.md \
        plugin/scripts/al-bin.sh plugin/scripts/al-fetch-release.sh LICENSE .github/workflows/release.yml \
        THIRD-PARTY-NOTICES.txt deny.toml about.toml; do
        cp -p "${REPO}/${f}" "${dir}/${f}"
    done
    git_fx "${dir}" init -q -b main
    git_fx "${dir}" add -A
    git_fx "${dir}" commit -q -m "fixture"
}

# Commits the change a negative case makes, so the case runs on a clean tree.
commit_fixture_change() {
    local dir="$1" msg="$2"
    git_fx "${dir}" add -A
    git_fx "${dir}" commit -q -m "${msg}"
}

test_hygiene_fixtures() {
    local fx="$t/hyg-base" n
    make_hygiene_fixture "${fx}"

    run_cmd bash "${fx}/scripts/check-release-hygiene.sh"
    expect_nonzero "hygiene fixture: unmodified copy stops at the submodule check"
    expect_in stdout "example schema URLs use" "hygiene fixture: unmodified copy passes the schema check"
    expect_in stderr "tree-sitter-al submodule directory is missing" "hygiene fixture: unmodified copy reaches the submodule check"
    local version
    version="v$(awk -F'"' '/^version = / { print $2; exit }' "${REPO}/extension.toml")"
    expect_in stdout "install text and plugin scripts name ${version}" "hygiene fixture: unmodified copy passes the tag text check"
    expect_in stdout "LICENSE present and staged into both release archives" "hygiene fixture: unmodified copy passes the license check"

    # License: the file is gone.
    fx="$t/hyg-license"
    make_hygiene_fixture "${fx}"
    rm "${fx}/LICENSE"
    commit_fixture_change "${fx}" "LICENSE removed"
    run_cmd bash "${fx}/scripts/check-release-hygiene.sh"
    expect_nonzero "hygiene fixture: a missing LICENSE is refused"
    expect_in stderr "missing LICENSE at the repository root" "hygiene fixture: refusal names the license check"

    # License: the Windows archive no longer gets it.
    fx="$t/hyg-license-stage"
    make_hygiene_fixture "${fx}"
    grep -v 'Copy-Item "LICENSE"' "${REPO}/.github/workflows/release.yml" > "${fx}/.github/workflows/release.yml"
    commit_fixture_change "${fx}" "Windows archive without LICENSE"
    run_cmd bash "${fx}/scripts/check-release-hygiene.sh"
    expect_nonzero "hygiene fixture: an archive without LICENSE is refused"
    expect_in stderr "found 1 of 2 copy lines" "hygiene fixture: refusal counts the copy lines"

    # Notices: the file is gone.
    fx="$t/hyg-notices"
    make_hygiene_fixture "${fx}"
    rm "${fx}/THIRD-PARTY-NOTICES.txt"
    commit_fixture_change "${fx}" "notices removed"
    run_cmd bash "${fx}/scripts/check-release-hygiene.sh"
    expect_nonzero "hygiene fixture: a missing notices file is refused"
    expect_in stderr "missing THIRD-PARTY-NOTICES.txt" "hygiene fixture: refusal names the notices file"

    # Notices: the Unix archive no longer gets the file.
    fx="$t/hyg-notices-stage"
    make_hygiene_fixture "${fx}"
    grep -v 'cp THIRD-PARTY-NOTICES.txt' "${REPO}/.github/workflows/release.yml" > "${fx}/.github/workflows/release.yml"
    commit_fixture_change "${fx}" "Unix archive without notices"
    run_cmd bash "${fx}/scripts/check-release-hygiene.sh"
    expect_nonzero "hygiene fixture: an archive without the notices file is refused"
    expect_in stderr "must copy THIRD-PARTY-NOTICES.txt into the Unix and the Windows archive (found 1 of 2 copy lines)" "hygiene fixture: refusal counts the notices copy lines"

    # Notices: cargo-deny allows a licence that cargo-about does not accept.
    fx="$t/hyg-notices-lists"
    make_hygiene_fixture "${fx}"
    grep -v '"Zlib",' "${REPO}/about.toml" > "${fx}/about.toml"
    commit_fixture_change "${fx}" "about.toml without Zlib"
    run_cmd bash "${fx}/scripts/check-release-hygiene.sh"
    expect_nonzero "hygiene fixture: differing licence lists are refused"
    expect_in stderr "accepted list of about.toml differs from the allow list of deny.toml" "hygiene fixture: refusal names the two lists"

    # The archive check is no longer called for the Windows archive.
    fx="$t/hyg-archive-check"
    make_hygiene_fixture "${fx}"
    grep -v 'run: bash scripts/check-release-archive.sh' "${REPO}/.github/workflows/release.yml" > "${fx}/.github/workflows/release.yml"
    commit_fixture_change "${fx}" "Windows archive not checked"
    run_cmd bash "${fx}/scripts/check-release-hygiene.sh"
    expect_nonzero "hygiene fixture: an archive that is not checked before upload is refused"
    expect_in stderr "found 1 of 2 calls" "hygiene fixture: refusal counts the archive check calls"

    # Regeneration modes rewrite the theme file. An uncommitted theme is refused
    # before any check or generator runs, and keeps its bytes.
    local mode
    for mode in --regenerate --full-regenerate; do
        fx="$t/hyg-theme${mode}"
        make_hygiene_fixture "${fx}"
        mkdir -p "${fx}/themes"
        printf '{"committed": true}\n' > "${fx}/themes/bc-themes.json"
        commit_fixture_change "${fx}" "theme file"
        printf '{"local edit": true}\n' > "${fx}/themes/bc-themes.json"
        run_cmd bash "${fx}/scripts/check-release-hygiene.sh" "${mode}"
        expect_nonzero "hygiene fixture ${mode}: an uncommitted theme is refused"
        expect_in stderr "themes/bc-themes.json" "hygiene fixture ${mode}: refusal lists the theme file"
        expect_in stderr "commit or revert them before running a generator" "hygiene fixture ${mode}: refusal comes from the uncommitted output check"
        [ "$(cat "${fx}/themes/bc-themes.json")" = '{"local edit": true}' ] \
            || fail "hygiene fixture ${mode}: the uncommitted theme lost its bytes"
        pass "hygiene fixture ${mode}: the uncommitted theme keeps its bytes"
    done

    # Schema URL: rewrite the first versioned schema URL to v0.3.0.
    fx="$t/hyg-schema"
    make_hygiene_fixture "${fx}"
    awk 'done_once == 0 && /\/v[0-9]+\.[0-9]+\.[0-9]+\/schemas\// { sub(/\/v[0-9]+\.[0-9]+\.[0-9]+\/schemas\//, "/v0.3.0/schemas/"); done_once = 1 } { print }' \
        "${fx}/examples/zed-settings.jsonc" > "$t/zed-settings.tmp"
    mv "$t/zed-settings.tmp" "${fx}/examples/zed-settings.jsonc"
    n="$(grep -c '/v0\.3\.0/schemas/' "${fx}/examples/zed-settings.jsonc" || true)"
    [ "${n}" -eq 1 ] || fail "hygiene schema fixture: expected 1 rewritten URL, found ${n}"
    commit_fixture_change "${fx}" "schema URL set to v0.3.0"
    run_cmd bash "${fx}/scripts/check-release-hygiene.sh"
    expect_nonzero "hygiene fixture: one schema URL at v0.3.0 is refused"
    expect_in stderr "example schema URLs must use" "hygiene fixture: refusal names the schema check"

    # The companion selects its native archive by Cargo package version.
    local file path
    for file in Cargo.toml extension.toml Cargo.lock; do
        fx="$t/hyg-debugger-${file}"
        make_hygiene_fixture "${fx}"
        path="extensions/al-debugger/${file}"
        awk -v file="${file}" '
            !changed && /^version = / && (file != "Cargo.lock" || prev == "name = \"zed-al-debugger\"") {
                $0 = "version = \"0.0.1\""
                changed = 1
            }
            { prev = $0; print }
        ' "${fx}/${path}" > "$t/stale"
        mv "$t/stale" "${fx}/${path}"
        commit_fixture_change "${fx}" "stale companion ${file}"
        run_cmd bash "${fx}/scripts/check-release-hygiene.sh"
        expect_nonzero "hygiene fixture: stale companion ${file} is refused"
        expect_in stderr "${path}" "hygiene fixture: refusal names ${path}"
    done

    # Cargo.lock: set the zed-al version (the line after its name) to 0.0.1.
    fx="$t/hyg-lock"
    make_hygiene_fixture "${fx}"
    awk 'prev == "name = \"zed-al\"" && /^version = / { sub(/"[^"]*"$/, "\"0.0.1\"") } { prev = $0; print }' \
        "${fx}/Cargo.lock" > "$t/Cargo.lock.tmp"
    mv "$t/Cargo.lock.tmp" "${fx}/Cargo.lock"
    n="$(grep -c '^version = "0\.0\.1"$' "${fx}/Cargo.lock" || true)"
    [ "${n}" -eq 1 ] || fail "hygiene lock fixture: expected 1 version line set to 0.0.1, found ${n}"
    commit_fixture_change "${fx}" "Cargo.lock zed-al set to 0.0.1"
    run_cmd bash "${fx}/scripts/check-release-hygiene.sh"
    expect_nonzero "hygiene fixture: zed-al at 0.0.1 in Cargo.lock is refused"
    expect_in stderr "Cargo.lock zed-al version" "hygiene fixture: refusal names the Cargo.lock check"


    # README: the Windows clone names an older tag.
    fx="$t/hyg-readme-tag"
    make_hygiene_fixture "${fx}"
    sed "s/--branch ${version}/--branch v0.4.0/" "${REPO}/README.md" > "${fx}/README.md"
    grep -qF -- "--branch v0.4.0" "${fx}/README.md" || fail "hygiene README fixture: no --branch line rewritten"
    commit_fixture_change "${fx}" "README clones v0.4.0"
    run_cmd bash "${fx}/scripts/check-release-hygiene.sh"
    expect_nonzero "hygiene fixture: README cloning v0.4.0 is refused"
    expect_in stderr "README.md:" "hygiene fixture: refusal names the README line"
    expect_in stderr "expected --branch ${version}" "hygiene fixture: refusal names the expected tag"

    # Release notes of this version without the Windows clone line.
    fx="$t/hyg-notes-tag"
    make_hygiene_fixture "${fx}"
    mkdir -p "${fx}/Docs/release-notes"
    printf '# Notes\n\nNo clone line.\n' > "${fx}/Docs/release-notes/${version}.md"
    commit_fixture_change "${fx}" "release notes without a clone line"
    run_cmd bash "${fx}/scripts/check-release-hygiene.sh"
    expect_nonzero "hygiene fixture: release notes without --branch are refused"
    expect_in stderr "Docs/release-notes/${version}.md has no" "hygiene fixture: refusal names the release notes"

    # A plugin script that still names an older release.
    fx="$t/hyg-plugin-tag"
    make_hygiene_fixture "${fx}"
    sed "s/^AL_RELEASE_TAG=\"${version}\"$/AL_RELEASE_TAG=\"v0.2.2\"/" "${REPO}/plugin/scripts/al-fetch-release.sh" \
        > "${fx}/plugin/scripts/al-fetch-release.sh"
    grep -q '^AL_RELEASE_TAG="v0.2.2"$' "${fx}/plugin/scripts/al-fetch-release.sh" \
        || fail "hygiene plugin fixture: AL_RELEASE_TAG not rewritten"
    commit_fixture_change "${fx}" "plugin names v0.2.2"
    run_cmd bash "${fx}/scripts/check-release-hygiene.sh"
    expect_nonzero "hygiene fixture: a plugin script at v0.2.2 is refused"
    expect_in stderr "plugin/scripts/al-fetch-release.sh must set AL_RELEASE_TAG=\"${version}\"" "hygiene fixture: refusal names the plugin script"
}

# Writes fake workflow runs to a JSON file in the shape gh run list --json prints.
# rows_json <file> <head sha> <event> <head branch> <status> <conclusion> [<status> <conclusion>]...
# Each status and conclusion pair after the first is one more run (databaseId 102, 103, ...)
# of the same sha, event and branch, listed after the first.
rows_json() {
    local file="$1" sha="$2" event="$3" branch="$4" id=101 sep=""
    shift 4
    {
        printf '['
        while [ "$#" -ge 2 ]; do
            printf '%s{"databaseId":%s,"status":"%s","conclusion":"%s","url":"https://example.invalid/runs/%s","headSha":"%s","headBranch":"%s","event":"%s"}' \
                "${sep}" "${id}" "$1" "$2" "${id}" "${sha}" "${branch}" "${event}"
            sep=","
            id=$((id + 1))
            shift 2
        done
        printf ']\n'
    } > "${file}"
}

# Runs require-ci-success.sh in the fixture repo with the stub gh. The rows come from the JSON file given first.
run_require_ci() {
    # shellcheck disable=SC2016 # $1 and $2 belong to the inner bash
    run_cmd env PATH="$t/bin:${PATH}" GH_STUB_JSON="$1" REQUIRE_CI=1 GH_TOKEN=x \
        GITHUB_REPOSITORY=owner/repo CI_WORKFLOW=CI CI_POLL_SECONDS=0 \
        CI_DISCOVERY_TIMEOUT_SECONDS=0 CI_TIMEOUT_SECONDS=0 \
        bash -c 'cd "$1" && exec "$2"' _ "$t/ci-repo" "${REPO}/scripts/require-ci-success.sh"
}

test_require_ci() {
    local g="$t/ci-repo" head_dev head_new
    command -v jq >/dev/null || fail "require ci tests need jq"
    mkdir -p "$t/bin" "${g}"

    # The stub answers "gh run list ... --jq FILTER" by applying FILTER to GH_STUB_JSON.
    # It ignores --event, --commit and the other flags, so the jq filter in the script decides.
    cat > "$t/bin/gh" <<'STUB'
#!/usr/bin/env bash
[ "$1 $2" = "run list" ] || { echo "stub gh: unexpected arguments: $*" >&2; exit 2; }
shift 2
filter=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --jq) filter="$2"; shift 2 ;;
        *) shift ;;
    esac
done
[ -n "${filter}" ] || { echo "stub gh: no --jq filter" >&2; exit 2; }
jq -r "${filter}" "${GH_STUB_JSON}"
STUB
    chmod 755 "$t/bin/gh"

    git_fx "${g}" init -q -b dev
    git_fx "${g}" commit -q --allow-empty -m "dev head"
    head_dev="$(git_fx "${g}" rev-parse HEAD)"
    git_fx "${g}" update-ref refs/remotes/origin/dev "${head_dev}"

    rows_json "$t/rows-pr.json" "${head_dev}" pull_request dev completed success
    run_require_ci "$t/rows-pr.json"
    expect_nonzero "require ci: completed success pull_request run is refused"
    expect_in stderr "no CI run was found" "require ci: pull_request run is not counted"

    rows_json "$t/rows-push-dev.json" "${head_dev}" push dev completed success
    run_require_ci "$t/rows-push-dev.json"
    expect_exit 0 "require ci: completed success push run on dev passes"
    expect_in stdout "CI succeeded for" "require ci: success line names the run"

    rows_json "$t/rows-failed.json" "${head_dev}" push dev completed failure
    run_require_ci "$t/rows-failed.json"
    expect_nonzero "require ci: a failed push run on dev is refused"
    expect_in stderr "none succeeded" "require ci: failed run refusal says none succeeded"
    expect_in stderr "https://example.invalid/runs/101" "require ci: failed run refusal names the run"

    # CI_TIMEOUT_SECONDS is 0, so a run that is still going ends in the timeout at once.
    rows_json "$t/rows-in-progress.json" "${head_dev}" push dev in_progress ""
    run_require_ci "$t/rows-in-progress.json"
    expect_nonzero "require ci: a run in progress past the timeout is refused"
    expect_in stderr "timed out waiting" "require ci: a run in progress is waited for, not refused at once"

    rows_json "$t/rows-pending.json" "${head_dev}" push dev pending ""
    run_require_ci "$t/rows-pending.json"
    expect_nonzero "require ci: a pending run past the timeout is refused"
    expect_in stderr "timed out waiting" "require ci: a pending run is waited for, not refused at once"

    rows_json "$t/rows-rerun.json" "${head_dev}" push dev completed failure completed success
    run_require_ci "$t/rows-rerun.json"
    expect_exit 0 "require ci: a failed attempt plus a successful rerun of the same commit passes"
    expect_in stdout "runs/102" "require ci: the pass names the successful rerun"

    rows_json "$t/rows-push-feature.json" "${head_dev}" push feature/x completed success
    run_require_ci "$t/rows-push-feature.json"
    expect_nonzero "require ci: push run on a feature branch is refused"
    expect_in stderr "no CI run was found" "require ci: feature branch run is not counted"

    # Last case: a new commit on dev that origin/dev does not have yet. Its run passes the
    # filter, so only the ancestry check can refuse it.
    git_fx "${g}" commit -q --allow-empty -m "unmerged commit"
    head_new="$(git_fx "${g}" rev-parse HEAD)"
    rows_json "$t/rows-push-new.json" "${head_new}" push dev completed success
    run_require_ci "$t/rows-push-new.json"
    expect_nonzero "require ci: passing run on a commit not on dev or main is refused"
    expect_in stderr "is not on dev or main" "require ci: refusal names the ancestry check"
}

# A tag needs a non-empty Docs/release-notes/<tag>.md. With the file present the
# run stops at the next missing piece of the fixture, the grammar submodule.
test_release_notes() {
    local fx="$t/hyg-notes" tag
    make_hygiene_fixture "${fx}"
    tag="v$(awk -F'"' '/^version = / { print $2; exit }' "${fx}/extension.toml")"
    git_fx "${fx}" tag "${tag}"

    run_cmd bash "${fx}/scripts/check-release-hygiene.sh" --tag "${tag}"
    expect_nonzero "release notes: a tag without notes is refused"
    expect_in stderr "missing Docs/release-notes/${tag}.md" "release notes: refusal names the notes file"

    mkdir -p "${fx}/Docs/release-notes"
    : > "${fx}/Docs/release-notes/${tag}.md"
    commit_fixture_change "${fx}" "empty release notes"
    git_fx "${fx}" tag -f "${tag}" >/dev/null
    run_cmd bash "${fx}/scripts/check-release-hygiene.sh" --tag "${tag}"
    expect_in stderr "missing Docs/release-notes/${tag}.md" "release notes: an empty notes file is refused"

    # shellcheck disable=SC2016 # the backticks are Markdown text
    printf '# Notes\n\n`git clone --recurse-submodules --branch %s <url>`\n' "${tag}" > "${fx}/Docs/release-notes/${tag}.md"
    commit_fixture_change "${fx}" "release notes"
    git_fx "${fx}" tag -f "${tag}" >/dev/null
    run_cmd bash "${fx}/scripts/check-release-hygiene.sh" --tag "${tag}"
    expect_nonzero "release notes: with notes the fixture stops at a later check"
    expect_in stdout "release notes Docs/release-notes/${tag}.md present" "release notes: the notes check passes"
    expect_in stderr "tree-sitter-al submodule directory is missing" "release notes: the run reaches the submodule check"
}

# A guard on the source text: prints each line of the files given that uses a bash 4
# feature, or a heredoc inside "$(...)", which bash 3.2 fails to parse when the heredoc
# body holds an apostrophe. The words are split so this function does not match itself.
# Word boundaries are spelled out because \b is a GNU extension to ERE. A grep status
# above 1 is an error, not "no hit", and fails the test. GUARD_GREP replaces grep in a test.
bash4_feature_hits() {
    local mf="map""file" ra="read""array" cp="co""proc" pattern f rc out
    pattern='^[^#]*((^|[;&|(])[[:space:]]*('"${mf}|${ra}"')([^A-Za-z0-9_]|$)|declare -A|local -A|\$\{[A-Za-z_][A-Za-z_0-9]*(,,|\^\^)|&[>]>|(^|[^A-Za-z0-9_])'"${cp}"'([^A-Za-z0-9_]|$))'
    for f in "$@"; do
        rc=0
        out="$("${GUARD_GREP:-grep}" -nE "${pattern}" "${f}")" || rc=$?
        [ "${rc}" -le 1 ] || fail "bash 3.2: grep exited ${rc} on ${f}, so the guard checked nothing"
        [ -z "${out}" ] || printf '%s\n' "${out}" | sed "s|^|${f#"${REPO}"/}:|"
        awk -v f="${f#"${REPO}"/}" '
            prev ~ /\$\([[:space:]]*$/ && /<<-?[[:space:]]*["'"'"']?[A-Za-z_]/ { print f ":" NR ": heredoc inside $(" }
            /\$\([^)]*<<-?[[:space:]]*["'"'"']?[A-Za-z_]/ { print f ":" NR ": heredoc inside $(" }
            { prev = $0 }' "${f}"
    done
}

# Stock macOS /bin/bash is 3.2, and make release-dryrun and the plugin hooks run there.
test_bash32_portability() {
    local fx="$t/hyg-bash32" f hits
    # Behaviour: the hygiene script with the bash 4 array builtins disabled, as on bash 3.2.
    make_hygiene_fixture "${fx}"
    printf 'enable -n mapfile readarray\n' > "$t/no-mapfile.bash"
    run_cmd env BASH_ENV="$t/no-mapfile.bash" bash "${fx}/scripts/check-release-hygiene.sh"
    expect_in stdout "example schema URLs use" "bash 3.2: hygiene schema check runs without mapfile"
    expect_in stderr "tree-sitter-al submodule directory is missing" "bash 3.2: hygiene without mapfile reaches the submodule check"

    # The guard finds a bash 4 feature in a file, and a grep error fails it instead of
    # reading as no hit.
    local mf="map""file" cp="co""proc"
    printf '#!/usr/bin/env bash\n# %s in a comment\n%ss=1\n  %s -t lines < input\nx=1; %s worker\n' \
        "${mf}" "${mf}" "${mf}" "${cp}" > "$t/bash4-fixture.sh"
    hits="$(bash4_feature_hits "$t/bash4-fixture.sh")"
    if ! { [ "$(grep -c . <<< "${hits}")" -eq 2 ] && grep -q ':4:' <<< "${hits}" && grep -q ':5:' <<< "${hits}"; }; then
        fail "bash 3.2: the guard should report lines 4 and 5 of the fixture, got: ${hits}"
    fi
    pass "bash 3.2: the guard finds a bash 4 feature and skips comments and longer names"
    printf '#!/bin/sh\necho "grep: bad pattern" >&2\nexit 2\n' > "$t/grep-error"
    chmod 755 "$t/grep-error"
    if (GUARD_GREP="$t/grep-error" bash4_feature_hits "$t/bash4-fixture.sh") > /dev/null 2>&1; then
        fail "bash 3.2: a grep error must fail the guard"
    fi
    pass "bash 3.2: a grep error fails the guard"

    hits="$(bash4_feature_hits "${REPO}"/scripts/*.sh "${REPO}"/plugin/scripts/*.sh "${REPO}"/plugin/tests/*.sh "${REPO}"/plugin/evals/*.sh)"
    [ -z "${hits}" ] || fail "bash 3.2: scripts use features stock macOS bash lacks: ${hits}"
    pass "bash 3.2: no bash 4 features or heredoc inside \$( in scripts and plugin scripts"

    # BASH32=/path/to/bash-3.2 also parses every script with that shell.
    if [ -n "${BASH32:-}" ]; then
        for f in "${REPO}"/scripts/*.sh "${REPO}"/plugin/scripts/*.sh "${REPO}"/plugin/tests/*.sh "${REPO}"/plugin/evals/*.sh; do
            "${BASH32}" -n "${f}" || fail "bash 3.2: ${f} does not parse under ${BASH32}"
        done
        pass "bash 3.2: every script parses under ${BASH32}"
    fi
}

# run_printed_checksum <label> <asset> <printed step> <PATH> <extract folder>
# Runs the line that al-bin.sh prints (checksum, mkdir, extract), in a directory with the
# archive and a checksums.txt that also lists a second asset. The printed grep has to leave
# that line out, or sha256sum -c fails on the file that is not there. After each refused
# run the extract folder must not hold the archive's file.
# Makes ${t}/sum-tool/sha256sum, a wrapper for this machine's checksum tool: GNU
# sha256sum where it exists, else `shasum -a 256` (stock macOS). The fixtures and
# the simulated Linux run call it, so the suite runs on both.
make_sum_tool() {
    local dir="$t/sum-tool" real
    [ ! -x "${dir}/sha256sum" ] || return 0
    mkdir -p "${dir}"
    if real="$(command -v sha256sum)"; then
        printf '#!/bin/sh\nexec "%s" "$@"\n' "${real}" > "${dir}/sha256sum"
    elif real="$(command -v shasum)"; then
        printf '#!/bin/sh\nexec "%s" -a 256 "$@"\n' "${real}" > "${dir}/sha256sum"
    else
        fail "neither sha256sum nor shasum is on PATH"
    fi
    chmod 755 "${dir}/sha256sum"
}

run_printed_checksum() {
    local label="$1" asset="$2" printed="$3" run_path="$4" data_bin="$5" fx
    make_sum_tool
    fx="$t/printed-checksum-${asset}"
    assert_in_t "${fx}"
    assert_in_t "${data_bin}"
    mkdir -p "${fx}/payload"
    rm -rf "${data_bin}"
    printf 'stand-in\n' > "${fx}/payload/al-lsp"
    tar -czf "${fx}/${asset}" -C "${fx}/payload" al-lsp
    cp -p "${fx}/${asset}" "${fx}/good-archive"
    (cd "${fx}" && "$t/sum-tool/sha256sum" "${asset}" && printf '%064d  %s\n' 0 al-other-platform.tar.gz) > "${fx}/checksums.txt"
    # shellcheck disable=SC2016 # $1 and $2 belong to the bash -c script
    run_cmd env -i PATH="${run_path}" bash -c 'cd "$1" && eval "$2"' _ "${fx}" "${printed}"
    expect_exit 0 "${label}: printed checksum step passes"
    expect_in stdout "${asset}: OK" "${label}: printed checksum step checks ${asset}"
    [ -f "${data_bin}/al-lsp" ] || fail "${label}: the printed step did not extract into ${data_bin}"
    pass "${label}: printed step extracts after a passed check"
    rm -rf "${data_bin}"
    # The step has to stop on each of these, also with a checksum tool that accepts an
    # empty list (the old shasum stub does).
    # A valid archive with other content: the extract would work if it ran.
    printf 'changed\n' > "${fx}/payload/al-lsp"
    tar -czf "${fx}/${asset}" -C "${fx}/payload" al-lsp
    # shellcheck disable=SC2016 # $1 and $2 belong to the bash -c script
    run_cmd env -i PATH="${run_path}" bash -c 'cd "$1" && eval "$2"' _ "${fx}" "${printed}"
    expect_nonzero "${label}: printed checksum step refuses a changed archive"
    [ ! -e "${data_bin}/al-lsp" ] || fail "${label}: a changed archive was extracted"
    pass "${label}: a changed archive is not extracted"
    rm -f "${fx}/${asset}"
    # shellcheck disable=SC2016 # $1 and $2 belong to the bash -c script
    run_cmd env -i PATH="${run_path}" bash -c 'cd "$1" && eval "$2"' _ "${fx}" "${printed}"
    expect_nonzero "${label}: printed checksum step refuses a missing archive"
    cp -p "${fx}/good-archive" "${fx}/${asset}"
    printf '%064d  %s\n' 0 al-other-platform.tar.gz > "${fx}/checksums.txt"
    # shellcheck disable=SC2016 # $1 and $2 belong to the bash -c script
    run_cmd env -i PATH="${run_path}" bash -c 'cd "$1" && eval "$2"' _ "${fx}" "${printed}"
    expect_nonzero "${label}: printed checksum step refuses a checksums.txt without the asset"
    [ ! -e "${data_bin}/al-lsp" ] || fail "${label}: an archive with no checksum line was extracted"
    pass "${label}: an archive with no checksum line is not extracted"
}

# al-bin.sh prints the manual install steps when it finds no binaries. They name the
# plugin's release tag, the asset for the platform uname reports and a checksum step.
# A copy of the script runs with a stub uname, a PATH without al-explorer and a data
# directory under $t, so nothing on this machine is found.
test_plugin_manual_install() {
    local dir="$t/plugin-manual" version case_os case_arch asset sum extract printed want_sum extract_cmd program
    assert_in_t "${dir}"
    mkdir -p "${dir}/plugin/scripts" "${dir}/stub" "${dir}/home"
    cp -p "${REPO}/plugin/scripts/al-bin.sh" "${dir}/plugin/scripts/al-bin.sh"
    version="v$(awk -F'"' '/^version = / { print $2; exit }' "${REPO}/extension.toml")"
    # Stands in for shasum before 6.01: -a 256 works, --ignore-missing is an unknown option.
    mkdir -p "${dir}/old-shasum"
    cat > "${dir}/old-shasum/shasum" <<'STUB'
#!/bin/sh
for arg in "$@"; do
    [ "${arg}" != --ignore-missing ] || { echo "Unknown option: ignore-missing" >&2; exit 1; }
done
[ "$1" != -a ] || shift 2
# Accepts a list with no line, the lenient case the printed step has to survive.
for arg in "$@"; do
    [ ! -f "${arg}" ] || [ -s "${arg}" ] || exit 0
done
exec sha256sum "$@"
STUB
    chmod 755 "${dir}/old-shasum/shasum"
    for case_os in "Linux x86_64 al-linux-x86_64.tar.gz sha256sum tar" \
        "Darwin arm64 al-macos-aarch64.tar.gz shasum tar" \
        "MINGW64_NT-10.0-19045 x86_64 al-windows-x86_64.zip sha256sum Expand-Archive"; do
        read -r case_os case_arch asset sum extract <<< "${case_os}"
        # shellcheck disable=SC2016 # $1 belongs to the stub script
        printf '#!/bin/sh\ncase "$1" in -s) echo %s ;; -m) echo %s ;; esac\n' "${case_os}" "${case_arch}" > "${dir}/stub/uname"
        chmod 755 "${dir}/stub/uname"
        run_cmd env -i HOME="${dir}/home" PATH="${dir}/stub:/usr/bin:/bin" CLAUDE_PLUGIN_DATA="${dir}/data" \
            bash "${dir}/plugin/scripts/al-bin.sh" al-explorer
        expect_exit 127 "plugin manual install ${case_os}: no binaries found"
        expect_in stderr "releases/download/${version}/${asset}" "plugin manual install ${case_os}: names ${asset} of ${version}"
        expect_in stderr "releases/download/${version}/checksums.txt" "plugin manual install ${case_os}: downloads checksums.txt"
        expect_in stderr "${sum}" "plugin manual install ${case_os}: checks the archive with ${sum}"
        want_sum="${sum}"
        [ "${sum}" != shasum ] || want_sum="shasum -a 256"
        expect_in stderr "grep -F -e \"  ${asset}\" -e \" *${asset}\" checksums.txt > ${asset}.sha256 && ${want_sum} -c ${asset}.sha256" "plugin manual install ${case_os}: checksum step"
        if grep -qF -- "--ignore-missing" <<< "${ERR}"; then
            fail "plugin manual install ${case_os}: prints --ignore-missing: ${ERR}"
        fi
        pass "plugin manual install ${case_os}: no --ignore-missing"
        printed="$(grep -F "checksums.txt > " <<< "${ERR}" | sed 's/^ *//' || true)"
        [ -n "${printed}" ] || fail "plugin manual install ${case_os}: no checksum step printed: ${ERR}"
        expect_in stderr "${extract}" "plugin manual install ${case_os}: extract command"
        case "${printed}" in
            *" -c ${asset}.sha256 && mkdir -p '${dir}/data/bin' && "*"${extract}"*) pass "plugin manual install ${case_os}: check, mkdir and extract are one line joined by &&" ;;
            *) fail "plugin manual install ${case_os}: the extract is not on the checksum line: ${printed}" ;;
        esac
        extract_cmd="${extract}"
        [ "${extract}" != tar ] || extract_cmd="tar -xzf"
        [ "$(grep -cF "${extract_cmd}" <<< "${ERR}")" -eq 1 ] || fail "plugin manual install ${case_os}: ${extract_cmd} is printed on more than one line: ${ERR}"
        pass "plugin manual install ${case_os}: one line holds ${extract_cmd}"
        if grep -qF "releases/latest" <<< "${ERR}"; then
            fail "plugin manual install ${case_os}: names releases/latest: ${ERR}"
        fi
        pass "plugin manual install ${case_os}: no releases/latest"
        if grep -qF "command not found" <<< "${ERR}"; then
            fail "plugin manual install ${case_os}: a printed step failed to run: ${ERR}"
        fi
        pass "plugin manual install ${case_os}: every step prints"
        # Last, because run_printed_checksum calls run_cmd, which overwrites ERR.
        if [ "${extract}" = tar ]; then
            if [ "${sum}" = shasum ]; then
                run_printed_checksum "plugin manual install ${case_os} with old shasum" "${asset}" "${printed}" "${dir}/old-shasum:$t/sum-tool:/usr/bin:/bin" "${dir}/data/bin"
                if command -v shasum >/dev/null 2>&1; then
                    run_printed_checksum "plugin manual install ${case_os} with this machine's shasum" "${asset}" "${printed}" "$(dirname "$(command -v shasum)"):/usr/bin:/bin" "${dir}/data/bin"
                else
                    echo "NOTE: no shasum on PATH, skipped the real shasum run for ${case_os}"
                fi
            else
                run_printed_checksum "plugin manual install ${case_os}" "${asset}" "${printed}" "$t/sum-tool:/usr/bin:/bin" "${dir}/data/bin"
            fi
        fi
    done
    # Under Git Bash, PowerShell gets the folder in its Windows form.
    cat > "${dir}/stub/cygpath" <<'STUB'
#!/bin/sh
[ "$1" = -w ] || exit 2
printf '%s\n' 'C:\fake\al-bc\bin'
STUB
    chmod 755 "${dir}/stub/cygpath"
    run_cmd env -i HOME="${dir}/home" PATH="${dir}/stub:/usr/bin:/bin" CLAUDE_PLUGIN_DATA="${dir}/data" \
        bash "${dir}/plugin/scripts/al-bin.sh" al-explorer
    expect_exit 127 "plugin manual install with cygpath: no binaries found"
    program="$(printed_powershell_program "${dir}/stub")"
    [ "${program}" = "Expand-Archive -Force al-windows-x86_64.zip 'C:\\fake\\al-bc\\bin'" ] \
        || fail "plugin manual install with cygpath: PowerShell would get: ${program}"
    pass "plugin manual install with cygpath: Expand-Archive gets the Windows path"
    rm -f "${dir}/stub/cygpath"
    # A single quote in the Windows path is doubled inside the PowerShell string.
    cat > "${dir}/stub/cygpath" <<'STUB'
#!/bin/sh
[ "$1" = -w ] || exit 2
printf '%s\n' 'C:\Users\O'\''Brien\al-bc\bin'
STUB
    chmod 755 "${dir}/stub/cygpath"
    run_cmd env -i HOME="${dir}/home" PATH="${dir}/stub:/usr/bin:/bin" CLAUDE_PLUGIN_DATA="${dir}/data" \
        bash "${dir}/plugin/scripts/al-bin.sh" al-explorer
    expect_exit 127 "plugin manual install with an apostrophe in the Windows path: no binaries found"
    program="$(printed_powershell_program "${dir}/stub")"
    [ "${program}" = "Expand-Archive -Force al-windows-x86_64.zip 'C:\\Users\\O''Brien\\al-bc\\bin'" ] \
        || fail "plugin manual install with an apostrophe: PowerShell would get: ${program}"
    pass "plugin manual install with an apostrophe: PowerShell doubles the quote"
    if grep -qF "command not found" <<< "${ERR}"; then
        fail "plugin manual install with an apostrophe: a printed step failed to run: ${ERR}"
    fi
    pass "plugin manual install with an apostrophe: every step prints"
    rm -f "${dir}/stub/cygpath" "${dir}/stub/powershell"

    # A data folder whose name holds a space, an apostrophe, a dollar sign before a
    # name and a double quote. The pasted line has to extract into that folder.
    local odd="${dir}/da ta'\$HOME\"x"
    # shellcheck disable=SC2016 # $1 belongs to the stub script
    printf '#!/bin/sh\ncase "$1" in -s) echo Linux ;; -m) echo x86_64 ;; esac\n' > "${dir}/stub/uname"
    run_cmd env -i HOME="${dir}/home" PATH="${dir}/stub:/usr/bin:/bin" CLAUDE_PLUGIN_DATA="${odd}" \
        bash "${dir}/plugin/scripts/al-bin.sh" al-explorer
    expect_exit 127 "plugin manual install into a folder with shell characters: no binaries found"
    printed="$(grep -F "checksums.txt > " <<< "${ERR}" | sed 's/^ *//' || true)"
    [ -n "${printed}" ] || fail "plugin manual install into a folder with shell characters: no checksum step printed: ${ERR}"
    run_printed_checksum "plugin manual install into a folder with shell characters" al-linux-x86_64.tar.gz "${printed}" "$t/sum-tool:/usr/bin:/bin" "${odd}/bin"
}

# Runs the extract step of the manual install line in ERR (the part after the last
# " && ") with a stub powershell in $1, and prints the program PowerShell would get.
printed_powershell_program() {
    local stub_dir="$1" printed step
    printed="$(grep -F "checksums.txt > " <<< "${ERR}" | sed 's/^ *//' || true)"
    step="${printed##* && }"
    cat > "${stub_dir}/powershell" <<'STUB'
#!/bin/sh
if [ "$#" -ne 3 ] || [ "$1" != -NoProfile ] || [ "$2" != -Command ]; then
    echo "unexpected arguments: $*" >&2
    exit 2
fi
printf '%s\n' "$3"
STUB
    chmod 755 "${stub_dir}/powershell"
    env -i PATH="${stub_dir}:/usr/bin:/bin" bash -c "${step}"
}

# Builds al-linux-x86_64.tar.gz and its digest list in $1 from the files in $1/stage.
pack_archive_fixture() {
    local dir="$1"
    make_sum_tool
    COPYFILE_DISABLE=1 tar -czf "${dir}/al-linux-x86_64.tar.gz" -C "${dir}/stage" .
    (cd "${dir}/stage" && find . -type f | sed 's|^\./||' | LC_ALL=C sort \
        | while IFS= read -r file; do "$t/sum-tool/sha256sum" "${file}"; done) \
        | sed 's|  |  al-linux-x86_64.tar.gz/|' > "${dir}/list"
}

# A fresh stage with every file a release archive has to hold.
make_archive_stage() {
    local dir="$1"
    assert_in_t "${dir}"
    rm -rf "${dir}"
    mkdir -p "${dir}/stage/bridge"
    printf 'lsp\n' > "${dir}/stage/al-lsp"
    printf 'explorer\n' > "${dir}/stage/al-explorer"
    printf 'MIT License\n' > "${dir}/stage/LICENSE"
    printf 'notices\n' > "${dir}/stage/THIRD-PARTY-NOTICES.txt"
    printf 'bridge\n' > "${dir}/stage/bridge/AlBridge.dll"
    printf '{}\n' > "${dir}/stage/bridge/AlBridge.runtimeconfig.json"
}

test_release_archive() {
    local check="${REPO}/scripts/check-release-archive.sh" fx="$t/archive" missing

    make_archive_stage "${fx}"
    pack_archive_fixture "${fx}"
    run_cmd bash "${check}" "${fx}/al-linux-x86_64.tar.gz" "${fx}/list"
    expect_exit 0 "archive check: a complete archive passes"
    expect_in stdout "holds 6 files" "archive check: counts the files"

    # The Windows leg writes its list with CRLF line ends.
    sed 's/$/\r/' "${fx}/list" > "${fx}/list-crlf"
    run_cmd bash "${check}" "${fx}/al-linux-x86_64.tar.gz" "${fx}/list-crlf"
    expect_exit 0 "archive check: a list with CRLF line ends passes"

    for missing in LICENSE THIRD-PARTY-NOTICES.txt al-explorer bridge/AlBridge.dll; do
        make_archive_stage "${fx}"
        rm "${fx}/stage/${missing}"
        pack_archive_fixture "${fx}"
        run_cmd bash "${check}" "${fx}/al-linux-x86_64.tar.gz" "${fx}/list"
        expect_nonzero "archive check: an archive without ${missing} is refused"
        expect_in stderr "does not hold ${missing}" "archive check: refusal names ${missing}"
    done

    # A file the list does not name: the extension would refuse this archive.
    make_archive_stage "${fx}"
    pack_archive_fixture "${fx}"
    cp -p "${fx}/list" "${fx}/list-before"
    printf 'added\n' > "${fx}/stage/._al-lsp"
    pack_archive_fixture "${fx}"
    run_cmd bash "${check}" "${fx}/al-linux-x86_64.tar.gz" "${fx}/list-before"
    expect_nonzero "archive check: a file the list does not name is refused"
    expect_in stderr "differ" "archive check: refusal says the two sets differ"

    # A name in the list that the archive does not hold.
    make_archive_stage "${fx}"
    pack_archive_fixture "${fx}"
    printf '%064d  al-linux-x86_64.tar.gz/bridge/Other.dll\n' 0 >> "${fx}/list"
    run_cmd bash "${check}" "${fx}/al-linux-x86_64.tar.gz" "${fx}/list"
    expect_nonzero "archive check: a listed file that is not in the archive is refused"

    # A file changed after the list was written.
    make_archive_stage "${fx}"
    pack_archive_fixture "${fx}"
    cp -p "${fx}/list" "${fx}/list-before"
    printf 'changed\n' > "${fx}/stage/al-lsp"
    pack_archive_fixture "${fx}"
    run_cmd bash "${check}" "${fx}/al-linux-x86_64.tar.gz" "${fx}/list-before"
    expect_nonzero "archive check: a changed file is refused"
    expect_in stderr "al-lsp in al-linux-x86_64.tar.gz has digest" "archive check: refusal names the changed file"

    # A link in the archive.
    make_archive_stage "${fx}"
    pack_archive_fixture "${fx}"
    ln -s al-lsp "${fx}/stage/al"
    COPYFILE_DISABLE=1 tar -czf "${fx}/al-linux-x86_64.tar.gz" -C "${fx}/stage" .
    run_cmd bash "${check}" "${fx}/al-linux-x86_64.tar.gz" "${fx}/list"
    expect_nonzero "archive check: an archive with a link is refused"
    expect_in stderr "holds a link" "archive check: refusal names the link"

    # The Windows archive, without unzip on PATH as on the Windows runner.
    make_archive_stage "${fx}"
    mv "${fx}/stage/al-lsp" "${fx}/stage/al-lsp.exe"
    mv "${fx}/stage/al-explorer" "${fx}/stage/al-explorer.exe"
    pack_archive_fixture "${fx}"
    sed 's/al-linux-x86_64.tar.gz/al-windows-x86_64.zip/; s/$/\r/' "${fx}/list" > "${fx}/list-zip"
    (cd "${fx}/stage" && python3 -m zipfile -c ../al-windows-x86_64.zip ./*)
    mkdir -p "${fx}/bin"
    printf '#!/bin/sh\nexit 127\n' > "${fx}/bin/unzip"
    chmod +x "${fx}/bin/unzip"
    run_cmd env PATH="${fx}/bin:${PATH}" bash "${check}" "${fx}/al-windows-x86_64.zip" "${fx}/list-zip"
    expect_exit 0 "archive check: a complete zip passes without unzip"
    expect_in stdout "holds 6 files" "archive check: counts the files of a zip"

    python3 -c '
import sys, zipfile
link = zipfile.ZipInfo("al")
link.create_system = 3
link.external_attr = 0o120777 << 16
zipfile.ZipFile(sys.argv[1], "a").writestr(link, "al-lsp.exe")' "${fx}/al-windows-x86_64.zip"
    run_cmd bash "${check}" "${fx}/al-windows-x86_64.zip" "${fx}/list-zip"
    expect_nonzero "archive check: a zip with a link is refused"
    expect_in stderr "holds a link" "archive check: refusal names the link of a zip"
}

# The live contract wrapper counts the rows of the harness summary table, so a
# run with skipped steps does not read as a pass for them. It refuses an output
# that is not one complete run.
test_live_contract_summary() {
    local script="${REPO}/scripts/live-bc-contracts.sh" head publish dap run debugged captures snapshot profile symbols tail

    head="$(printf '%s\n' "running 1 test" "--- step publish ---" "" "=== Live BC contract summary ===" \
        "$(printf '%-20s %-6s %-46s detail' step result 'BC API')")"
    publish="$(contract_row publish PASS 'POST /dev/apps' 'published')"
    dap="$(contract_row 'dap attach' SKIP 'debugger hub, dev/debug breakpoints' 'needs a test run')"
    run="$(contract_row 'live test run' SKIP 'dev/TestRunnerHub' 'not available')"
    debugged="$(contract_row 'dap from live test' PASS 'debugger hub, dev/TestRunnerHub' 'ok')"
    captures="$(contract_row 'live test snapshots' PASS 'debugger hub, dev/TestRunnerHub' 'ok')"
    snapshot="$(contract_row 'snapshot debugging' PASS 'v2.0/{env}/snapshotdebugger/attach' 'ok')"
    profile="$(contract_row profiling PASS 'snapshotdebugger attach' 'ok')"
    symbols="$(contract_row 'symbol download' PASS 'GET /dev/packages (server route)' 'ok')"
    tail="$(printf '%s\n' "ok" "" "test result: ok. 1 passed; 0 failed")"

    summarise_contract "${head}" "${publish}" "${dap}" "${run}" "${debugged}" "${captures}" "${snapshot}" "${profile}" "${symbols}" "${tail}"
    expect_exit 0 "live contract summary: a complete run with skips"
    expect_in stdout "publish              PASS" "live contract summary: the test output passes through"
    expect_in stdout "Live BC contract steps: 6 passed, 2 skipped, 0 failed." "live contract summary: counts the rows"
    expect_in stdout "no evidence for them: dap attach, live test run." "live contract summary: names the skipped steps"

    summarise_contract "running 0 tests" "" "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out"
    expect_exit 1 "live contract summary: no test matched the name"
    expect_in stdout "expected 1 contract test to run, found 0" "live contract summary: says that no test ran"

    summarise_contract "running 1 test" "ok"
    expect_exit 1 "live contract summary: the table is missing"
    expect_in stdout "expected 1 summary table, found 0" "live contract summary: says that the table is missing"

    summarise_contract "${head}" "${publish}" "${dap}" "${debugged}" "${captures}" "${snapshot}" "${profile}" "${symbols}" "${tail}"
    expect_exit 1 "live contract summary: a step is missing"
    expect_in stdout "missing step: live test run" "live contract summary: names the missing step"

    summarise_contract "${head}" "${publish}" "${publish}" "${dap}" "${run}" "${debugged}" "${captures}" "${snapshot}" "${profile}" "${symbols}" "${tail}"
    expect_exit 1 "live contract summary: a repeated step"
    expect_in stdout "repeated step: publish" "live contract summary: shows the repeated row"

    summarise_contract "${head}" "publish PASS" "${publish}" "${dap}" "${run}" "${debugged}" "${captures}" "${snapshot}" "${profile}" "${symbols}" "${tail}"
    expect_exit 1 "live contract summary: a corrupted row"
    expect_in stdout "unknown step: publish PASS" "live contract summary: shows the corrupted row"

    summarise_contract "${head}" "${publish/PASS/FAIL}" "${dap}" "${run}" "${debugged}" "${captures}" "${snapshot}" "${profile}" "${symbols}" "${tail}"
    expect_exit 1 "live contract summary: a failed step"
    expect_in stdout "5 passed, 2 skipped, 1 failed." "live contract summary: counts the failed step"
}

# contract_row <step> <result> <api> <detail>
contract_row() {
    printf '%-20s %-6s %-46s %s' "$@"
}

# Runs the summary over its arguments, one line each.
summarise_contract() {
    # shellcheck disable=SC2016 # the positional parameters belong to the bash -c script
    run_cmd bash -c 'script="$1"; shift; printf "%s\n" "$@" | bash "${script}" --summarise-steps' _ "${script}" "$@"
}

# A commit whose CI run passed can fail the policy later, when an advisory is
# published. The release workflow runs the policy again in the job that every
# build waits for.
test_dependency_policy() {
    local g="$t/policy" job
    mkdir -p "${g}/scripts" "${g}/bin"
    cp "${REPO}/scripts/check-dependency-policy.sh" "${g}/scripts/"
    # The stub fails the manifest named in DENY_FAILS and logs each call.
    cat > "${g}/bin/cargo" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "${DENY_LOG}"
[ "$3" != "${DENY_FAILS:-}" ]
STUB
    cp "${g}/bin/cargo" "${g}/bin/cargo-deny"
    chmod +x "${g}/bin/cargo" "${g}/bin/cargo-deny"

    run_cmd env PATH="${g}/bin:${PATH}" DENY_LOG="${g}/log" bash "${g}/scripts/check-dependency-policy.sh"
    expect_exit 0 "dependency policy: every graph passes"
    [ "$(wc -l < "${g}/log")" -eq 3 ] || fail "dependency policy: want 3 graphs, got: $(cat "${g}/log")"
    pass "dependency policy: checks the workspace, the grammar and its generator"

    : > "${g}/log"
    run_cmd env PATH="${g}/bin:${PATH}" DENY_LOG="${g}/log" DENY_FAILS=Cargo.toml \
        bash "${g}/scripts/check-dependency-policy.sh"
    expect_exit 1 "dependency policy: a failing graph blocks"
    expect_in stderr "the policy fails for Cargo.toml" "dependency policy: names the failing graph"
    [ "$(wc -l < "${g}/log")" -eq 3 ] || fail "dependency policy: a failure must not hide the other graphs"
    pass "dependency policy: the other graphs are still checked"

    run_cmd env PATH=/usr/bin:/bin bash "${g}/scripts/check-dependency-policy.sh"
    if [ ! -x /usr/bin/cargo-deny ] && [ ! -x /bin/cargo-deny ]; then
        expect_exit 3 "dependency policy: a missing cargo-deny is an error"
    fi

    job="$(awk '/^  release-preflight:/ { on = 1; next } on && /^  [a-z]/ { exit } on' \
        "${REPO}/.github/workflows/release.yml")"
    grep -qF './scripts/check-dependency-policy.sh' <<< "${job}" \
        || fail "dependency policy: release-preflight does not run it"
    grep -q 'needs: release-preflight' "${REPO}/.github/workflows/release.yml" \
        || fail "dependency policy: the builds do not wait for release-preflight"
    pass "dependency policy: the release builds wait for it"
}

test_debugger_bundle() {
    local fx="$t/debugger" pkg wasm zip version commit schema checker
    make_hygiene_fixture "$fx"
    pkg="$fx/extensions/al-debugger"
    cp -R "$REPO/extensions/al-debugger/"{LICENSE,README.md,debug_adapter_schemas} "$pkg/"
    cp "$REPO/scripts/"{check-debugger-package.py,check-zed-wasm-component.sh} "$fx/scripts/"
    checker="$fx/scripts/check-debugger-package.py"
    schema="$pkg/debug_adapter_schemas/al-debugger.json"
    version="$(awk -F'"' '/^version = / { print $2; exit }' "$fx/extension.toml")"
    commit="$(git_fx "$fx" rev-parse --short=12 HEAD)"
    wasm="$fx/zed_al_debugger.wasm"
    zip="$fx/al-debugger.zip"
    # Synthetic component header and build.rs stamp. No Cargo or native build.
    printf '\000asm\015\000\001\000%s+git.%s' "$version" "$commit" > "$wasm"
    run_cmd python3 "$checker" --bundle "$wasm" "$zip" --tag "v$version"
    expect_exit 0 "debugger: matching release and component"
    touch -t 200101010101 "$schema"
    python3 "$checker" --bundle "$wasm" "$fx/again.zip" >/dev/null
    cmp "$zip" "$fx/again.zip" || fail "debugger: archive depends on source timestamps"
    python3 - "$pkg" "$wasm" "$zip" <<'PY'
from pathlib import Path
from sys import argv
from zipfile import ZipFile

root, wasm, archive = map(Path, argv[1:])
with ZipFile(archive) as package:
    names = ["LICENSE", "debug_adapter_schemas/al-debugger.json", "extension.toml", "extension.wasm"]
    assert sorted(package.namelist()) == names
    for name in names:
        source = wasm if name == "extension.wasm" else root / name
        assert package.read(name) == source.read_bytes()
PY
    pass "debugger: reproducible runtime files and licence only"
    run_cmd python3 "$checker" --bundle "$wasm" "$zip" --tag "v$version+local"
    expect_nonzero "debugger: tag with build metadata would break native downloads"
    cp "$wasm" "$fx/zed_al.wasm"
    run_cmd python3 "$checker" --bundle "$fx/zed_al.wasm" "$zip"
    expect_nonzero "debugger: full extension artifact refused"
    sed 's/^version = .*/version = "0.0.1"/' "$REPO/extensions/al-debugger/extension.toml" > "$pkg/extension.toml"
    run_cmd python3 "$checker" --bundle "$wasm" "$zip"
    expect_in stderr "Companion and full extension versions differ" "debugger: stale manifest"
    cp "$REPO/extensions/al-debugger/extension.toml" "$pkg/"
    mv "$schema" "$schema.save"
    run_cmd python3 "$checker" --bundle "$wasm" "$zip"
    expect_nonzero "debugger: missing schema"
    mv "$schema.save" "$schema"
    printf '.dirty' >> "$wasm"
    run_cmd python3 "$checker" --bundle "$wasm" "$zip"
    expect_nonzero "debugger: dirty build stamp"
    printf '\000asm\015\000\001\0000.0.1+git.%s' "$commit" > "$wasm"
    run_cmd python3 "$checker" --bundle "$wasm" "$zip"
    expect_nonzero "debugger: stale WASM version"
    printf '\000asm\001\000\000\000%s+git.%s' "$version" "$commit" > "$wasm"
    run_cmd python3 "$checker" --bundle "$wasm" "$zip"
    expect_nonzero "debugger: core module"
    printf '\n[language_servers.other]\n' >> "$pkg/extension.toml"
    run_cmd python3 "$checker" --bundle "$wasm" "$zip"
    expect_in stderr "Only register the debugger" "debugger: conflicting registration"
}

main() {
    test_debugger_bundle
    test_plugin_manual_install
    test_live_contract_summary
    test_dependency_policy
    test_release_archive
    test_bash32_portability
    test_grammar_ancestry
    test_glibc_floor
    test_hygiene_fixtures
    test_release_notes
    test_require_ci
    echo "test-release-scripts: all passed"
}

main
