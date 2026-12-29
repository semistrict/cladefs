# Reviews, Bug Discipline, and Dead Ends

## Agents check agents: split roles and hotbed reviews

Models make tests and code agree by weakening the tests, and approve their own work (doc-17).
So:

- **Split roles** when one agent writes the failing test and another the fix (a bug's reproducer, best-of-N): each session writes its role, `implement` or `test`, to `.agent-role` at its worktree's root before anything else, and `scripts/agent-role-guard.py` (a hook in `.claude/settings.json`) holds it to its side: an implementer can't touch tests, specs, mutants or known failures, nor take an assertion out of code; a test writer can't touch code.
- **Use standard hotbed reviews.**
  Follow the `hotbed-reviews` skill.
  Before running a reviewer, pin the exact change with `hotbed review request`.
  Use the configured reviewer and follow `prs-with-hotbed-review` if it cannot complete the review.
  - Record `hotbed review start <id>`, `findings`, then `finish` or `fail` for each pass.
    The caller records these for network-isolated read-only reviewers.
    Accept or dismiss every finding as you act on it and share `hotbed review link <id>` with the user.
  - Keep fixes in separate commits between rounds.
    Review only the new commits, with at most four rounds in total.
  - Load-bearing changes (`virtio_extent` and the `fs/dax.c` patches, the Peer WAL and `BlockDevice` journal, the extent store's and bucket's commit paths, frozen formats/ratchets, unsafe code, atomics) must pass review before landing.
    A finding counts once its reproducer is written and red.

## Specialized reviewers and path-to-doc routing

Separate cheap mechanical review passes from deep `verifying-reviewer` passes:

- `.claude/agents/test-signal-reviewer.md` reviews only added/grown tests for trivial unit tests, wall-clock sleeps, bloated matrices, or tests bent around bugs.
- `.claude/agents/surface-parity-reviewer.md` reviews the whole diff and the PR **Surfaces** checklist for missed sibling surfaces (`cladefsctl`/`go/`, `sim` coverage guards, `workers/cladefs-gc` wasm32, `libmachine`/macOS HVF, `tools/falsim`, `formats/`, `gpl/`).
- `.claude/agents/verifying-reviewer.md` stays focused on deep correctness, concurrency, crash recovery, and security.

When reviewing or changing files matching a path below, load the matching internal doc first:

| Path prefix | Internal doc to read |
|---|---|
| `crates/formats/`, `formats/`, `crates/*_proto/` | [frozen-formats.md](frozen-formats.md) |
| `crates/cladefsd/`, `crates/cladefs_core/`, `crates/local_cell/`, `crates/bucket_cell/` | [trust-and-runtime.md](trust-and-runtime.md), [../memory-ordering.md](../memory-ordering.md) |
| `crates/cladefs/tests/sim/`, `crates/spec_models/`, `tools/falsim/` | [testing-and-verification.md](testing-and-verification.md), [../testing.md](../testing.md) |
| `crates/libmachine*/`, `crates/machined/`, `crates/machine_net/` | [libmachine.md](libmachine.md) |
| `gpl/`, `crates/unkernel_host/`, `crates/cladefs_guest/`, `crates/fused_guest/` | [unkernel-wasm64.md](unkernel-wasm64.md) |
| `vendor/firecracker`, `vendor/workerd`, `tools/workerd/` | [firecracker-and-workerd.md](firecracker-and-workerd.md) |
| `BUILD.bazel`, `MODULE.bazel`, `.bazelrc`, `tools/bazel/` | [build-and-bazel.md](build-and-bazel.md) |
| `profiles/`, `scripts/profiles.py` | [profiling.md](profiling.md), [../../profiles/SCHEMA.md](../../profiles/SCHEMA.md) |

## Every bug exposes a blind spot: close it, then look around it

A bug or crash, however it was found and whoever caused it, shows code the tests don't exercise or don't check.
The fix is half the work.
For each one:

1. **Name the blind spot:** why the tests stayed green.
   The path never ran; it ran and nothing checked the result; a fake differs from the real thing; an assertion is off in that build; the failure needs two things no test combines.
2. **Add the test for the class, not the instance:** extend a generator, an oracle, a fake or an invariant, so that it finds this bug and its kin.
   Put the bug back and see the test go red.
   A seed pinned as a regression test is on top of this, not instead of it.
3. **Look around it:** find the same blind spot elsewhere.
   Search for code sharing the pattern, and use coverage (`scripts/sim-coverage.sh` and `scripts/coverage-branches.py` for protocol code, or `CLADEFS_GUEST_KERNEL_BUILD=coverage` for the guest kernel) to list what near the bug no test runs.
   Each place found gets a test or a task.
4. **Record it** in the fix's task notes: how it was found, the blind spot, the test added, and what step 3 turned up.
   Testing too large for the fix goes in a task under TASK-149, ranked by how likely it is to find bugs.

It is done when those notes exist and the test went red with the bug back.

## Every bug questions the structure: could this class be made impossible?

Before fixing a bug, think hard about the structure of the code around it, at every level up to the architecture.
Could the code have been shaped so that this whole class of bug can't happen: a type that can't hold the bad state, one owner of what two places keep in step, an interface with no wrong order to call it in?
Is anything about how it's structured suboptimal, even at a very high level?
Look across past bugs too: the board's `type=bug` tasks of the area, `dead-ends/` and `git log` show whether this one is a repeat.

- **A small structural problem:** refactor first, in a commit of its own, then fix the bug on top.
- **A fundamental or architectural reason, above all one a pattern of bugs points to:** bring it to the user's attention, with the bugs it explains and what you'd change.
  Don't restructure on your own, and don't let the fix hide it: fix the bug as it stands if that can't wait.

Say what you concluded in the fix's task notes, even if the structure is fine.

## Dead ends: check them before you try, add to them when you stop

`dead-ends/` holds every approach that was tried and given up on, a file each, kept for good, so that nothing is tried again blind.

- Before designing or trying an approach, read `dead-ends/` for it (`rg` the directory for the subsystem and the idea).
  If it is there, say so, and go on only with what is different this time.
- When you give up on an approach, or a measurement shows it isn't worth landing, add its file in the same change that records the decision, whether or not any code of it survives.
- A wrong theory that cost real time counts, as does an experiment that worked but can't land.
- Keep the files true: if a dead end's "Reopen if" comes about and it then works, update its file to say so rather than delete it.
  Don't delete files.

Each file is `dead-ends/<short-kebab-name>.md`, short, with these parts:

```markdown
# <the approach, in a line>

**Tried:** date, tasks, branches or commits it lives on.
**Idea:** why it looked right.
**Result:** what happened, with the numbers and the runs that show it.
**Why it's dead:** the reason, not the symptom.
**Reopen if:** what would have to change.
```
