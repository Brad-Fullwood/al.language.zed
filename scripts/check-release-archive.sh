#!/usr/bin/env bash
# Checks one packaged release archive against its digest list, before upload.
#
#   scripts/check-release-archive.sh <archive> <digest list>
#
# <archive> is al-<platform>.tar.gz or al-<platform>.zip. <digest list> has one
# `<sha256>  <archive name>/<path>` line per file, as release.yml writes it.
# The check fails unless
#   - the archive holds both programs, bridge/AlBridge.dll with its
#     runtimeconfig, LICENSE and THIRD-PARTY-NOTICES.txt,
#   - the files of the archive and the names of the list are the same set, so
#     the extension and the plugin, which refuse a file the list does not name,
#     accept the archive,
#   - every file has the digest the list gives,
#   - the archive holds no link.
set -euo pipefail

fail() {
    echo "check-release-archive: $1" >&2
    exit 1
}

# Extracts zip <1> into <2> and prints its names. Python reads it, because the
# Windows runner has no unzip. Python writes a link as an ordinary file, so a
# link is refused here.
unpack_zip() {
    local python
    for python in python3 python; do
        "$python" -c '' >/dev/null 2>&1 && break
        python=
    done
    [ -n "$python" ] || fail "reading a .zip needs python3"
    "$python" -I -c '
import stat, sys, zipfile
with zipfile.ZipFile(sys.argv[1]) as archive:
    for entry in archive.infolist():
        if stat.S_ISLNK(entry.external_attr >> 16):
            sys.exit(f"check-release-archive: the archive holds a link: {entry.filename}")
        sys.stdout.buffer.write(entry.filename.encode() + b"\n")
    archive.extractall(sys.argv[2])
' "$1" "$2"
}

[ "$#" -eq 2 ] || {
    echo "usage: $0 <archive> <digest list>" >&2
    exit 2
}
archive=$1
list=$2
[ -f "$archive" ] || fail "no archive at $archive"
[ -f "$list" ] || fail "no digest list at $list"
name=$(basename "$archive")

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/files"

# Names come from the archive's own table, so an entry the extractor would fold
# away (a macOS ._ entry) still counts. Folder entries end with a slash.
case "$name" in
    *.tar.gz)
        tar -tzf "$archive" >"$work/table"
        tar -xzf "$archive" -C "$work/files"
        lsp=al-lsp
        explorer=al-explorer
        ;;
    *.zip)
        unpack_zip "$archive" "$work/files" >"$work/table"
        lsp=al-lsp.exe
        explorer=al-explorer.exe
        ;;
    *) fail "$name is neither .tar.gz nor .zip" ;;
esac
sed -e 's|\\|/|g' -e 's|^\./||' "$work/table" | grep -v -e '/$' -e '^$' -e '^\.$' | LC_ALL=C sort >"$work/have"

links=$(find "$work/files" -type l | head -n 3)
[ -z "$links" ] || fail "$name holds a link: $links"

for required in "$lsp" "$explorer" bridge/AlBridge.dll bridge/AlBridge.runtimeconfig.json LICENSE THIRD-PARTY-NOTICES.txt; do
    grep -qxF "$required" "$work/have" || fail "$name does not hold $required"
done

# The Windows leg writes the list with CRLF line ends.
tr -d '\r' <"$list" >"$work/list"
bad=$(grep -v -E "^[0-9a-f]{64}  ${name}/.+$" "$work/list" | head -n 3 || true)
[ -z "$bad" ] || fail "$list has a line that is not '<sha256>  ${name}/<path>': $bad"
sed "s|^[0-9a-f]*  ${name}/||" "$work/list" | LC_ALL=C sort >"$work/listed"
if ! diff "$work/have" "$work/listed" >"$work/diff"; then
    cat "$work/diff" >&2
    fail "the files of $name (<) and the names in $list (>) differ"
fi

if command -v sha256sum >/dev/null 2>&1; then
    sum() { sha256sum "$1" | cut -d' ' -f1; }
else
    sum() { shasum -a 256 "$1" | cut -d' ' -f1; }
fi
while read -r digest path; do
    file=${path#"${name}/"}
    actual=$(sum "$work/files/$file")
    [ "$actual" = "$digest" ] || fail "$file in $name has digest $actual, and $list gives $digest"
done <"$work/list"

echo "check-release-archive: $name holds $(wc -l <"$work/have" | tr -d ' ') files, all in $list with matching digests"

# Only a compatible runner can execute the archive. Cross builds check its
# contents above and the release workflow sends it to the matching runner.
if [ -n "${AL_SMOKE_RELEASE:-}" ]; then
    fixture="$AL_SMOKE_RELEASE"
    bin=$(cd "$work/files" && pwd)
    (
        cd "$fixture"
        "$bin/$lsp" --version
        trap '"$bin/$explorer" daemon-shutdown || true' EXIT
        for attempt in 1 2; do
            "$bin/$explorer" --json search "Hello World" >"$bin/result-$attempt.json"
            grep -Eq '"name":[[:space:]]*"Hello World"' "$bin/result-$attempt.json" ||
                fail "$name did not find the fixture on search $attempt"
        done
    )
fi
