#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# Checks that every Markdown file git has, tracked or new, keeps a line per sentence (.rumdl.toml),
# with rumdl (MIT); --fix rewraps those that don't. rumdl comes from its release, checked by its
# digest, kept in target/ once fetched. CI's markdown job runs this.
#
#   scripts/markdown.sh [--fix]
set -euo pipefail
cd "$(dirname "$0")/.."
case "${1-}" in
    "") command=check ;;
    --fix) command=fmt ;;
    *) echo "usage: scripts/markdown.sh [--fix]" >&2; exit 2 ;;
esac
version=0.4.4
case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) platform=x86_64-unknown-linux-musl sum=790ee6380c6dc5488f66eb8bfdcf0148132641cd797db89f2b7ad75a950f88c0 ;;
    Linux-aarch64) platform=aarch64-unknown-linux-musl sum=d7ac186cd48b5f7740c985f1106a4f1be761e852d273aa1d1bd2d6b29547b45a ;;
    Darwin-x86_64) platform=x86_64-apple-darwin sum=56e8dadf905bc879b30fc38e6efe728409d7bb26b6170622dd9ffb75d0b5e202 ;;
    Darwin-arm64) platform=aarch64-apple-darwin sum=6ee1a1063538cc8d999634d050540ce52f9dc4b166fc667d140d5703bfd0ff92 ;;
    *) echo "markdown.sh: no rumdl for $(uname -s) $(uname -m)" >&2; exit 2 ;;
esac
name=rumdl-v$version-$platform
rumdl=target/$name/rumdl
if [[ ! -x $rumdl ]]; then
    mkdir -p "target/$name"
    archive=target/$name.tar.gz
    curl -fsSL -o "$archive" \
        "https://github.com/rvben/rumdl/releases/download/v$version/$name.tar.gz"
    echo "$sum  $archive" | shasum -a 256 -c - > /dev/null
    tar -xzf "$archive" -C "target/$name" rumdl
    rm "$archive"
fi
# What git has, so no submodule's nor a build's; a file deleted but not yet staged is skipped.
files=()
while IFS= read -r -d '' file; do
    [[ ! -f $file ]] || files+=("$file")
done < <(git ls-files -z --cached --others --exclude-standard -- '*.md')
"$rumdl" "$command" --config .rumdl.toml "${files[@]}" || {
    status=$?
    [[ $command == fmt ]] || echo "markdown.sh: run scripts/markdown.sh --fix" >&2
    exit "$status"
}
