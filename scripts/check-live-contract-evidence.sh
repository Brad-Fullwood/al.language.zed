#!/usr/bin/env bash
# check-live-contract-evidence.sh -- The release status file of a version must
# say what the live BC contract did on that release.
#
# Usage: scripts/check-live-contract-evidence.sh <release-status.json> <version>
#
# The file passes when `published.tag` is v<version> and either
# `published.liveContract` holds the step counts that
# scripts/live-bc-contracts.sh prints ("N passed, M skipped, K failed") as
# {"passed": N, "skipped": M, "failed": K}, or `published.unverifiedOnTag`
# lists "liveContract" because the contract was not run on the tag.

set -euo pipefail

[ "$#" -eq 2 ] || { echo "usage: $0 <release-status.json> <version>" >&2; exit 2; }

python3 -I - "$1" "$2" <<'PY'
import json
import sys

path, version = sys.argv[1], sys.argv[2]


def fail(text):
    print(f"ERROR: {path}: {text}", file=sys.stderr)
    sys.exit(1)


try:
    with open(path, encoding="utf-8") as handle:
        status = json.load(handle)
except (OSError, ValueError) as error:
    fail(f"cannot read the release status: {error}")

published = status.get("published") if isinstance(status, dict) else None
if not isinstance(published, dict):
    fail("has no 'published' object")
if published.get("tag") != f"v{version}":
    fail(f"published.tag is {published.get('tag')!r}, expected 'v{version}'")

live = published.get("liveContract")
unverified = published.get("unverifiedOnTag", [])
if not isinstance(unverified, list):
    fail("published.unverifiedOnTag is not a list")
listed = "liveContract" in unverified

if live is not None and listed:
    fail("has live contract counts and also lists liveContract as unverified")
if live is not None:
    if not isinstance(live, dict):
        fail("published.liveContract is not an object")
    counts = []
    for key in ("passed", "skipped", "failed"):
        value = live.get(key)
        if type(value) is not int or value < 0:
            fail(f"published.liveContract.{key} is {value!r}, expected a count")
        counts.append(value)
    print("OK: live BC contract steps on v{}: {} passed, {} skipped, {} failed".format(version, *counts))
elif listed:
    print(f"OK: v{version} lists the live BC contract as not run on the tag")
else:
    fail("has neither published.liveContract counts nor liveContract in published.unverifiedOnTag")
PY
