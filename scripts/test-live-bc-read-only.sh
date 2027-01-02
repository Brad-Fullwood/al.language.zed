#!/usr/bin/env bash
# Offline wrapper regression. Only the fake runner sees the selector.
set -euo pipefail
wrapper="$(dirname -- "${BASH_SOURCE[0]}")/live-bc-contracts.sh"
scratch="$(mktemp -d)"
trap 'rm -rf -- "$scratch"' EXIT
export calls="$scratch/calls"
export AL_LIVE_BC_TENANT=example.invalid AL_LIVE_BC_ENVIRONMENT=Sandbox
export AL_LIVE_BC_VERSION=26.5.0.0 BC_ACCESS_TOKEN=synthetic
unset AL_LIVE_BC_PROJECT AL_LIVE_BC_COMPANY BC_TOKEN BASH_ENV

cat >"$scratch/cargo" <<'FAKE'
#!/usr/bin/env bash
echo "$*" >>"$calls"
echo 'synthetic-private-output'
case "$reply" in
    empty) echo 'running 0 tests' ;;
    wrong) printf 'running 1 test\ntest live_bc_dap_attach_repeats ... ok\n' ;;
    duplicate) printf 'running 2 tests\ntest live_bc_read_only_contract ... ok\n' ;;
    ok|failed)
        printf 'running 1 test\ntest live_bc_read_only_contract ... ok\n'
        [[ "$reply" == ok ]] ;;
esac
FAKE
chmod +x "$scratch/cargo"
export PATH="$scratch:$PATH"

check() {
    local expected="$1" status=0
    shift
    : >"$calls"
    bash "$wrapper" "$@" >"$scratch/output" 2>&1 || status=$?
    [[ "$status" == "$expected" ]]
    if grep -Eq 'synthetic|example[.]invalid' "$scratch/output"; then exit 1; fi
    if [[ "$expected" == 2 || "$1" == --preflight-only ]]; then
        [[ ! -s "$calls" ]]
    else
        [[ "$(<"$calls")" == 'test --frozen -p al-test-harness --test live_bc_contract live_bc_read_only_contract -- --exact --ignored --format pretty --test-threads=1' ]]
    fi
    if [[ "$status" == 0 && "$1" == --read-only ]]; then
        grep -q '^PASS read-only:' "$scratch/output"
        grep -q 'Excluded DAP attach' "$scratch/output"
    elif grep -q '^PASS read-only:' "$scratch/output"; then
        exit 1
    fi
}

export reply=ok
check 0 --preflight-only
# Neither read-only nor rejected options may create or remove a project.
export TMPDIR="$scratch/missing"
export AL_LIVE_BC_TENANT=1b7a9471-d313-4aa4-99e8-7a6c762c8e7d
check 0 --read-only
AL_LIVE_BC_TENANT=example.invalid check 2 --read-only
AL_LIVE_BC_ENVIRONMENT=Production check 2 --read-only
AL_LIVE_BC_TIMEOUT_SECS=3601 check 2 --read-only
AL_LIVE_BC_PROJECT="$scratch/missing" check 2 --read-only
BC_ACCESS_TOKEN=' ' check 2 --read-only
AL_LIVE_BC_VERSION=' ' check 2 --read-only
check 2 --preflight-only --read-only
check 2 --read-only --publish
check 2 --read-onl
BC_ACCESS_TOKEN='' check 2 --read-only
BC_TOKEN=conflict check 2 --read-only
AL_LIVE_BC_COMPANY=' ' check 2 --read-only
AL_LIVE_BC_VERSION='' check 2 --read-only
check 0 --read-only
for reply in empty wrong duplicate failed; do
    check 1 --read-only
done
echo 'Read-only wrapper checks passed.'
