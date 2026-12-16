#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# Checks out this worktree's submodules at the commits HEAD names, borrowing their objects from
# mirrors that every worktree of the repository shares, so that a new worktree downloads only the
# commits the mirrors lack. T3 Code runs it as a new worktree's setup (t3.json: its
# worktreeSubmodules "none" leaves the submodules to this script); run it by hand in any worktree.
#
# git keeps a linked worktree's submodule repositories under .git/worktrees/<worktree>/modules,
# one clone each, so `git submodule update --init` downloads each submodule's whole history again
# for every worktree (~85 MB here, minutes when GitHub is slow). Instead each submodule is cloned
# with --reference to a mirror in the common git dir (<common>/submodule-mirrors/<name>), whose
# objects it reads through objects/info/alternates. A mirror never prunes, so that no worktree
# loses an object it borrows when a branch such as Firecracker's series is rewritten.
#
# A submodule configured `update = none` (vendor/tlx, gpl/rekernel) is left out, as git leaves it.
set -euo pipefail

root=$(git rev-parse --show-toplevel)
common=$(git -C "$root" rev-parse --path-format=absolute --git-common-dir)
mirrors=$common/submodule-mirrors
cd "$root"

# Whether repository $1 exists and holds commit $2.
has() {
    [[ -d $1 ]] && git -C "$1" cat-file -e "$2^{commit}" 2>/dev/null
}

# Brings the mirror of submodule $1 (fetched from $2) to hold commit $3.
mirror() {
    local name=$1 url=$2 commit=$3
    local dir=$mirrors/$name
    if [[ ! -d $dir ]]; then
        mkdir -p "$(dirname "$dir")"
        rm -rf "$dir.partial" # a clone killed before its rename
        # The main checkout's own clone of the submodule, when it has one, saves downloading what
        # it holds; --dissociate copies it, so that the mirror stands alone.
        git clone --mirror --reference-if-able "$common/modules/$name" --dissociate -- "$url" "$dir.partial"
        git -C "$dir.partial" config gc.pruneExpire never
        git -C "$dir.partial" config gc.auto 0
        mv "$dir.partial" "$dir"
    fi
    has "$dir" "$commit" && return
    # A commit not yet pushed (a gitlink committed with its submodule's work) is only in the clones
    # of the main checkout and the worktrees: take it from the first that has it.
    local clone
    for clone in "$common/modules/$name" "$common"/worktrees/*/modules/"$name"; do
        if has "$clone" "$commit"; then
            # By name, which upload-pack refuses for a commit that is no ref's tip unless told not to;
            # kept under a ref of its own, which the mirror's fetches from origin leave alone.
            git -C "$dir" fetch --upload-pack='git -c uploadpack.allowAnySHA1InWant=true upload-pack' \
                "$clone" "$commit:refs/local/$commit"
            return
        fi
    done
    # No --prune: a ref deleted upstream keeps its commits here for the worktrees borrowing them.
    git -C "$dir" fetch origin
    if ! has "$dir" "$commit"; then
        # A commit no branch holds any more (a pointer to a rewritten series): ask for it by name.
        git -C "$dir" fetch origin "$commit"
    fi
}

# The submodules to check out: name, path and commit, from HEAD's gitlinks.
names=() paths=() commits=() urls=()
while IFS= read -r -d '' entry; do
    key=${entry%%$'\n'*}
    path=${entry#*$'\n'}
    name=${key#submodule.}
    name=${name%.path}
    [[ $(git config --get "submodule.$name.update" || true) == none ]] && continue
    gitlink=$(git ls-tree HEAD -- "$path")
    [[ $gitlink == 160000\ commit\ * ]] || continue # no longer a submodule at HEAD
    commit=${gitlink#160000 commit }
    url=$(git config --get "submodule.$name.url" || git config -f .gitmodules --get "submodule.$name.url")
    if [[ $url == ./* || $url == ../* ]]; then
        echo "$name: relative submodule URL $url is not supported" >&2
        exit 1
    fi
    names+=("$name") paths+=("$path") commits+=("${commit%%$'\t'*}") urls+=("$url")
done < <(git config -f .gitmodules -z --get-regexp '^submodule\..*\.path$')

mkdir -p "$mirrors"
# One lock for every mirror, held while they are brought up to date: worktrees created together
# would otherwise clone or fetch the same mirror at once. flock's lock belongs to the open file,
# which this shell keeps open on fd 9 after perl (on macOS and Linux alike, unlike flock(1)) exits.
exec 9>"$mirrors/.lock"
perl -MFcntl=:flock -e 'open(my $fd, ">&=", 9) or die "fd 9: $!\n"; flock($fd, LOCK_EX) or die "lock: $!\n"'
for i in "${!names[@]}"; do
    mirror "${names[$i]}" "${urls[$i]}" "${commits[$i]}"
done
exec 9>&-

for i in "${!names[@]}"; do
    git submodule update --init --reference "$mirrors/${names[$i]}" -- "${paths[$i]}"
done
# Their own submodules, if they gain any, the usual way.
git submodule update --init --recursive
