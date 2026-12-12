#!/usr/bin/env bash
# flutter-action extracts Windows SDK archives from Git Bash, including on
# runners where Git for Windows no longer supplies Info-ZIP.
set -euo pipefail
if ! command -v unzip >/dev/null; then
    choco install unzip --yes --no-progress
    hash -r
fi

# Exercise the action's exact flags even when the Flutter cache is warm.
probe=$(mktemp -d)
trap 'rm -r -- "$probe"' EXIT
cd "$probe"
python -c 'import zipfile
with zipfile.ZipFile("sdk.zip", "w") as archive:
    archive.writestr("flutter/bin/probe", b"ready")'
unzip -q -o sdk.zip -d unpacked
test "$(cat unpacked/flutter/bin/probe)" = ready
