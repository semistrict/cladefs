# Firecracker and workerd Submodules

## NEVER accidentally revert `vendor/firecracker` when committing

**WARNING:** `vendor/firecracker` is a git submodule.
When another session advances it on `main` and you pull, merge, or rebase in an older worktree, git updates the branch's pointer to the new commit but leaves the submodule checkout on disk at its old commit, so `git status` shows `modified: vendor/firecracker`.
Running `git add -A`, `git add .`, or `git commit -a` then **silently reverts `vendor/firecracker`** back to the stale commit (this broke `main` in `b781ff302` / TASK-166 and `dc265368e` / board 10879).

- **Never use `git add -A`, `git add .`, or `git commit -a`.**
  Stage explicit file paths only.
- **Check `git diff --cached -- vendor/firecracker`** before every commit and push: unless you intentionally updated the Firecracker series, `vendor/firecracker` must not appear in your diff.
- If `vendor/firecracker` shows modified after a pull, merge, or rebase, sync it to `HEAD` with `git submodule update --init vendor/firecracker`, never `git add vendor/firecracker`.
- Intentional Firecracker series updates must also update `.gitmodules` and `vendor/firecracker.rewrites` (when rewriting a series), and pass `scripts/firecracker-forward.sh origin/main HEAD`.
- The series' tip builds both ways against cladefs's crates as they are (`scripts/firecracker-series-check.sh`, CI's `firecracker-series`); the commits below it are not held to today's crates (the user's call, 2026-12-05, after board 16100's rewrite to r9).
  A change to what the `cladefs` feature takes of `crates/virtio_extent` or `crates/cladefs` may go on top of the series as a commit of its own; a rewrite (`cladefs-v1.18.0-rN+1`, its line in `vendor/firecracker.rewrites`) is for when the series itself should read cleanly.

## workerd: built only when asked, never in a normal build or CI

workerd's cluster runs on SQLite cells (board 16889) from `vendor/workerd`, a submodule of `semistrict/workerd`, branch `cladefs`, always based on Cloudflare's latest main (the user, 2026-12-08: it must never slow down a normal build, nor CI).
Its `update = none` keeps every `git submodule update --init [--recursive]` (CI's checkouts, hotbed's bases) from cloning it, and `.bazelignore` keeps `//...` out of it.
workerd's `MODULE.bazel` uses `include()`, which only a root module may, so workerd builds as a workspace of its own, never as a `bazel_dep`.

- **Build it:** `bazel run //tools/workerd [-- BAZEL_ARGS...]` checks the submodule out at its pinned commit and builds `//src/workerd/server:workerd` with workerd's Bazel.
  Nothing else may depend on it.
- **Test it on cells:** `bazel run //tools/workerd:test [-- BAZEL_ARGS...]` (Linux) builds this tree's `cladefsd` and `libsqlite_cladefs_ext.so` and runs workerd's cluster suite with each node beside a cladefsd of its own, its objects' databases in SQLite cells (`ClusterConfig.cells`; `--test_filter=RE` narrows it).
  The process running it needs `/dev/userfaultfd`.
  `bazel run //tools/workerd:test -- --multithreaded` selects the two-node worker pool suite.
  Append `--test_env=CLUSTER_CELLS_EMBEDDED=1` to run either suite with an embedded daemon per node.
- **Change workerd:** in a worktree of `semistrict/workerd`, on `cladefs` rebased onto Cloudflare's main.
  Every commit pinned gets a permanent tag in the fork, `cladefs-pin-<first 12 of its SHA>`, pushed before the pin moves: a rebase force-pushes `cladefs`, and the pin's fetch by SHA (`--depth 1`) needs the commit kept on a tag for every older cladefs commit to build.
  Move the pin with `git -C vendor/workerd checkout <commit>`, then `git add vendor/workerd` by name.
- **A stale checkout:** after the pin moves, a worktree that built workerd once shows `modified: vendor/workerd`.
  `git submodule update --init` skips it (`update = none`): resync with `git submodule update --checkout vendor/workerd` (or another `bazel run //tools/workerd`), never `git add -A`.
