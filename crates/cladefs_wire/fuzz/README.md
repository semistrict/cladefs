# Fuzzing the wire's messages

Harnesses for what a VM process and a daemon send each other, across the trust boundary.
Each decoder must refuse what it can't read, never panic, hang or allocate past what its input says.

| Harness | Input |
| --- | --- |
| `fuzz_codec_messages` | a message carrying no descriptors, its `Header`'s bytes, then its payload, decoded as each kind a daemon or a VM process reads |
| `fuzz_memory_backend_json` | JSON frames for `memory_backend::FromVmm` and `memory_backend::ToVmm` |
| `fuzz_memory_backend_private_runs` | `memory_backend::for_each_private_run` run-table parser |

They are in `crates/cladefs_wire/tests/fuzz_wire.rs`:

    # Fast seed replay + smoke mutations:
    bazel test //crates/cladefs_wire:cladefs_wire_fuzz_test

    # Full LLVM SanCov 8-bit edge + CmpLog coverage-guided fuzzing:
    bazel test --config=fuzz --test_output=all //crates/cladefs_wire:cladefs_wire_fuzz_test

    # Longer campaign, in seconds a harness:
    bazel test --config=fuzz --test_output=all \
        --test_env=CLADEFS_FUZZ_SECS=60 \
        //crates/cladefs_wire:cladefs_wire_fuzz_test

`fuzz_targets/message.rs` is the cargo-fuzz target these replaced, which nothing builds.
