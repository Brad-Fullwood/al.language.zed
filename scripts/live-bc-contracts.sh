#!/usr/bin/env bash
set -euo pipefail

unavailable() {
    echo "UNAVAILABLE: $*" >&2
    exit 2
}

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
repo_root="$(cd -- "$script_dir/.." && pwd -P)"
generated_project=""

cleanup() {
    if [[ -n "$generated_project" && -d "$generated_project" ]]; then
        rm -rf -- "$generated_project"
    fi
}
trap cleanup EXIT

# The steps that live_bc_contract.rs reports, in any order.
CONTRACT_STEPS="publish,dap attach,live test run,dap from live test,live test snapshots,snapshot debugging,profiling,symbol download"

# Passes the output of the contract test through and adds a count of its
# summary table: steps passed, skipped and failed, and the skipped steps by
# name. A skipped step was not run, so "no step failed" is not a pass for it.
# The table has the step name in columns 1 to 20 and the result in 22 to 27.
#
# Fails when the output is not the result of one contract run: no test matched
# the name, the table is missing, or a step is missing, repeated, unknown or
# without a result. A failed step fails it too.
summarise_steps() {
    awk -v steps="$CONTRACT_STEPS" '
        function reject(text) { problems = problems "  " text "\n" }
        BEGIN { wanted = split(steps, order, ","); for (i in order) known[order[i]] = 1 }
        { print }
        /^=== Live BC contract summary ===$/ { tables++; on = 1; next }
        /^running [0-9]+ tests?$/ { ran += $2 }
        on && /^step +result/ { next }
        # The test harness prints its own result after the table.
        on && /^(ok$|FAILED$|test |error:|Error:|$)/ { on = 0 }
        on {
            status = substr($0, 22, 6); gsub(/ /, "", status)
            name = substr($0, 1, 20); sub(/ +$/, "", name)
            if (!(name in known)) { reject("unknown step: " $0); next }
            if (seen[name]++) { reject("repeated step: " $0); next }
            if (status == "PASS") passed++
            else if (status == "SKIP") { skipped++; names = names (names == "" ? "" : ", ") name }
            else if (status == "FAIL") failed++
            else reject("no result: " $0)
        }
        END {
            printf "\nLive BC contract steps: %d passed, %d skipped, %d failed.\n", passed, skipped, failed
            if (skipped > 0)
                printf "Skipped steps were not run, so this run is no evidence for them: %s.\n", names
            if (ran != 1) reject("expected 1 contract test to run, found " ran + 0)
            if (tables != 1) reject("expected 1 summary table, found " tables + 0)
            for (i = 1; i <= wanted; i++) if (!seen[order[i]]) reject("missing step: " order[i])
            if (problems != "") printf "This output is not a complete contract run:\n%s", problems
            exit (problems != "" || failed > 0)
        }'
}

# Reads a contract test output on stdin and prints it with the count. Used by
# scripts/test-release-scripts.sh.
if [[ $# -eq 1 && "$1" == "--summarise-steps" ]]; then
    summarise_steps
    exit
fi

require_non_blank() {
    local name="$1"
    [[ "${!name:-}" =~ [^[:space:]] ]] || unavailable "$name must be set and non-blank"
}

prepare_repository_fixture() {
    require_non_blank AL_LIVE_BC_TENANT
    require_non_blank AL_LIVE_BC_ENVIRONMENT
    require_non_blank AL_LIVE_BC_VERSION

    local tenant="$AL_LIVE_BC_TENANT"
    local environment="$AL_LIVE_BC_ENVIRONMENT"
    local tenant_pattern='^[[:alnum:]][[:alnum:].-]*[[:alnum:]]$'
    local environment_pattern='^[[:alnum:]_. -]+$'
    if [[ ! "$tenant" =~ $tenant_pattern ]] || [[ "$tenant" == *..* ]]; then
        unavailable "AL_LIVE_BC_TENANT must be a tenant GUID or domain"
    fi
    [[ "$environment" =~ $environment_pattern ]] ||
        unavailable "AL_LIVE_BC_ENVIRONMENT contains unsupported characters"

    local fixture_source="$repo_root/crates/al-test-harness/data/live_bc_contract_project"
    [[ -f "$fixture_source/app.json" ]] ||
        unavailable "repository live-BC fixture is missing app.json"
    [[ -f "$fixture_source/.vscode/launch.json.in" ]] ||
        unavailable "repository live-BC fixture is missing launch.json.in"

    local fixture_project="$fixture_source"
    if [[ "$mode" != --read-only ]]; then
        generate_project "$fixture_source" "$tenant" "$environment"
        fixture_project="$generated_project"
    fi

    local breakpoint_file="src/LiveContractTests.Codeunit.al"
    local marker_count breakpoint_line
    marker_count="$(
        grep -c 'LIVE_BC_BREAKPOINT' "$fixture_project/$breakpoint_file" || true
    )"
    [[ "$marker_count" == "1" ]] ||
        unavailable "repository live-BC fixture must contain exactly one breakpoint marker"
    breakpoint_line="$(
        awk '/LIVE_BC_BREAKPOINT/ { print NR; exit }' \
            "$fixture_project/$breakpoint_file"
    )"

    export AL_LIVE_BC_PROJECT="$fixture_project"
    export AL_LIVE_BC_CONFIG="Live BC Contract"
    export AL_LIVE_BC_TEST_CODEUNIT_ID="98100"
    export AL_LIVE_BC_TEST_CODEUNIT_NAME="Live Contract Tests"
    export AL_LIVE_BC_TEST_METHOD="PublishDebugAndSnapshot"
    export AL_LIVE_BC_BREAKPOINT_FILE="$breakpoint_file"
    export AL_LIVE_BC_BREAKPOINT_LINE="$breakpoint_line"
}

generate_project() {
    local fixture_source="$1" tenant="$2" environment="$3"
    generated_project="$(mktemp -d "${TMPDIR:-/tmp}/al-live-bc-contract.XXXXXX")"
    cp -R "$fixture_source/." "$generated_project/"

    local epoch day half build revision fixture_version
    epoch="$(date -u +%s)"
    day="$((epoch / 86400))"
    half="$(((epoch % 86400) / 43200))"
    build="$((day * 2 + half))"
    revision="$((epoch % 43200))"
    ((build <= 65535)) ||
        unavailable "generated fixture version no longer fits an AL version component"
    fixture_version="1.1.${build}.${revision}"
    local app_json="$generated_project/app.json"
    local app_json_tmp
    app_json_tmp="$(mktemp "$generated_project/.app.json.XXXXXX")" ||
        unavailable "could not create the generated fixture manifest replacement"
    if ! sed \
        "s/\"version\": \"1.0.0.0\"/\"version\": \"$fixture_version\"/" \
        "$app_json" >"$app_json_tmp"; then
        unavailable "could not write the generated fixture version"
    fi
    mv -- "$app_json_tmp" "$app_json"

    local launch_template
    launch_template="$(<"$generated_project/.vscode/launch.json.in")"
    launch_template="${launch_template//@TENANT@/$tenant}"
    launch_template="${launch_template//@ENVIRONMENT@/$environment}"
    printf '%s\n' "$launch_template" >"$generated_project/.vscode/launch.json"
    rm -- "$generated_project/.vscode/launch.json.in"
}

mode="${1:-}"
if (( $# > 1 )) || { (( $# == 1 )) && [[ "$mode" != --preflight-only && "$mode" != --read-only ]]; }; then
    unavailable "unknown argument"
fi
if [[ "$mode" == --read-only ]]; then
    [[ "${AL_LIVE_BC_TENANT:-}" == 1b7a9471-d313-4aa4-99e8-7a6c762c8e7d ]] ||
        unavailable "read-only requires the CDX tenant GUID"
    [[ "${AL_LIVE_BC_ENVIRONMENT-Sandbox}" == Sandbox ]] ||
        unavailable "read-only requires Sandbox"
    if [[ ! "${AL_LIVE_BC_TIMEOUT_SECS-300}" =~ ^[1-9][0-9]{0,3}$ ]] ||
        (( ${AL_LIVE_BC_TIMEOUT_SECS-300} > 3600 )); then
        unavailable "read-only timeout must be from 1 through 3600"
    fi
fi

# Name resolution needs the guarded live companies API. Preflight only checks syntax.
if [[ ${AL_LIVE_BC_COMPANY+x} ]]; then
    [[ "$AL_LIVE_BC_COMPANY" =~ [^[:space:]] && ! "$AL_LIVE_BC_COMPANY" =~ [[:cntrl:]] ]] ||
        unavailable "AL_LIVE_BC_COMPANY must be a non-blank single-line company name"
fi

if [[ -z "${AL_LIVE_BC_PROJECT:-}" ]]; then
    prepare_repository_fixture
fi

required=(
    AL_LIVE_BC_TENANT
    AL_LIVE_BC_PROJECT
    AL_LIVE_BC_CONFIG
    AL_LIVE_BC_TEST_CODEUNIT_ID
    AL_LIVE_BC_TEST_CODEUNIT_NAME
    AL_LIVE_BC_TEST_METHOD
    AL_LIVE_BC_BREAKPOINT_FILE
    AL_LIVE_BC_BREAKPOINT_LINE
    AL_LIVE_BC_VERSION
)
for name in "${required[@]}"; do
    require_non_blank "$name"
done

[[ -d "$AL_LIVE_BC_PROJECT" ]] ||
    unavailable "AL_LIVE_BC_PROJECT is not a directory"
live_project="$(cd "$AL_LIVE_BC_PROJECT" && pwd -P)"
[[ -f "$live_project/app.json" ]] ||
    unavailable "AL_LIVE_BC_PROJECT has no app.json"

[[ "$AL_LIVE_BC_TEST_CODEUNIT_ID" =~ ^[1-9][0-9]*$ ]] ||
    unavailable "AL_LIVE_BC_TEST_CODEUNIT_ID must be a positive integer"
[[ "$AL_LIVE_BC_BREAKPOINT_LINE" =~ ^[1-9][0-9]*$ ]] ||
    unavailable "AL_LIVE_BC_BREAKPOINT_LINE must be a positive 1-based integer"
[[ "${AL_LIVE_BC_TIMEOUT_SECS:-300}" =~ ^[1-9][0-9]*$ ]] ||
    unavailable "AL_LIVE_BC_TIMEOUT_SECS must be a positive integer"

if [[ "$AL_LIVE_BC_BREAKPOINT_FILE" = /* ]]; then
    breakpoint_file="$AL_LIVE_BC_BREAKPOINT_FILE"
else
    breakpoint_file="$live_project/$AL_LIVE_BC_BREAKPOINT_FILE"
fi
[[ -f "$breakpoint_file" ]] ||
    unavailable "AL_LIVE_BC_BREAKPOINT_FILE does not identify an existing file"

access_token="${BC_ACCESS_TOKEN:-}"
legacy_token="${BC_TOKEN:-}"
[[ "$access_token" =~ [^[:space:]] || "$legacy_token" =~ [^[:space:]] ]] ||
    unavailable "BC_ACCESS_TOKEN or BC_TOKEN must provide a headless AAD bearer token"
if [[ -n "$access_token" && -n "$legacy_token" && "$access_token" != "$legacy_token" ]]; then
    unavailable "BC_ACCESS_TOKEN and BC_TOKEN are both set to different values"
fi

export AL_LIVE_BC_PROJECT="$live_project"

if [[ $# -eq 1 && "$1" == "--preflight-only" ]]; then
    echo "Live BC contract preflight passed; company lookup and live operations were not run."
    exit 0
fi
if [[ $# -eq 1 && "$1" == "--read-only" ]]; then
    echo "Live BC read-only subset. Requires the installed fixture."
    echo "Excluded publish and symbol download (no installation or package writes)."
    echo "Excluded DAP attach, live test run, DAP from live test, live test snapshots, snapshot debugging and profiling (no test jobs or debug sessions)."
    # A stale selector runs zero tests successfully. Require the exact test
    # and its success, independently of the eight-step release summary.
    cd -- "$repo_root"
    if ! cargo test --frozen -p al-test-harness --test live_bc_contract \
        live_bc_read_only_contract -- --exact --ignored --format pretty --test-threads=1 |
        awk '
            /^running [0-9]+ tests?$/ { runs++; count += $2 }
            /^test live_bc_read_only_contract \.\.\. ok$/ { passed++ }
            END { exit !(runs == 1 && count == 1 && passed == 1) }
        '; then
        echo "Read-only contract failed or incomplete. Check target, company and installed fixture. No publish attempted." >&2
        exit 1
    fi
    echo "PASS read-only: company metadata, liveCustomers, liveWork"
    exit 0
fi

echo "=== Live Business Central contract profile ==="
echo "The bearer token is present and will not be printed."

cargo build -p al-lsp --bin al-lsp -p al-explorer --bin al-explorer
# With pipefail a failing test run ends the script here, after the count.
cargo test -p al-test-harness --test live_bc_contract \
    live_bc_publish_dap_test_and_snapshot_contract \
    -- --ignored --nocapture --test-threads=1 | summarise_steps

echo "Live Business Central contract profile: no step failed. See the count above for the steps that were skipped."
