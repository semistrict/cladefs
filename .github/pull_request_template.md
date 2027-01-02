## Problem

<!-- Summarize the bug, missing invariant, or goal in 1-2 sentences, and link any board task or issue. -->

## Change

<!-- Summarize what changed and why, noting any structural refactor done first. -->

## Surfaces

<!-- Check every surface this change touches, or explain briefly why an unchecked surface is unaffected (do not leave blank or write only "N/A"). -->

- [ ] `cladefsd` / Linux host path (`cladefs_core`, `local_cell`, `bucket_cell`)
- [ ] `sim` / unified MadSim coverage guards (`crates/cladefs/tests/sim/coverage_guards.rs`, `rpc_inventory.rs`, `sim/rpc.rs`)
- [ ] `cladefsctl` & Go client (`go/`, `crates/cladefs_proto/`)
- [ ] `workers/cladefs-gc` wasm32 collector (`crates/gc_wasm/`)
- [ ] `libmachine` / macOS HVF & `machined`
- [ ] `tools/falsim` / `//:falsim_bins`
- [ ] `formats/` frozen formats & storage ratchet
- [ ] `gpl/` fused Wasm64 `unkernel` guests

## Verification

<!-- List commands run (`scripts/check-changed.py --compact`, `scripts/prove-fix.py`, `bazel test ...`) and what passed. -->

<!--
Trailers (required in this PR description when applicable, because squash merges use the PR description as the commit message):
Weakens-tests: <board task or why removing/loosening a check, or adding a new #[allow(...)] / rust-rules exemption, does not weaken coverage>
Breaks-format: question <uq_... ID of the D7 question approving any edit/deletion of formats/ corpus or raised oldest bound>
-->
