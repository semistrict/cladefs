# Fuzzing a bucket's objects

Targets for what a bucket can hold: its objects are untrusted until a MAC is checked, and the keyless collector checks none, so each decoder must refuse what it can't read, never panic, hang or allocate past what its input says.

| Harness | Input |
| --- | --- |
| `fuzz_object_tail` | a segment's tail, as a fetch reads it: its footer and table, checked against their CRCs (`object::Tail::of`) |
| `fuzz_checkpoint` | a checkpoint, as the keyless collector reads it (`checkpoint::decode`) |
| `fuzz_small_objects` | the first byte picks a decoder for the rest: each kind of a bucket's objects, or of a part of one with a version of its own (`bucket_cell::samples::Object`) |

They are in `crates/bucket_cell/tests/fuzz_bucket_cell.rs`, seeded with an object of every kind (`bucket_cell::samples`).
The first two repair the CRCs of half their inputs, so that mutations reach what a CRC guards:

    # Fast seed replay + smoke mutations:
    bazel test //crates/bucket_cell:bucket_cell_fuzz_test

    # Full LLVM SanCov 8-bit edge + CmpLog coverage-guided fuzzing:
    bazel test --config=fuzz --test_output=all //crates/bucket_cell:bucket_cell_fuzz_test

    # Longer campaign: seconds a harness, and a corpus kept from run to run:
    bazel test --config=fuzz --test_output=all \
        --test_env=CLADEFS_FUZZ_SECS=60 --test_env=CLADEFS_FUZZ_CORPUS_DIR=/path/to/corpus \
        //crates/bucket_cell:bucket_cell_fuzz_test

`fuzz_targets/` holds the cargo-fuzz targets these replaced, which nothing builds.
