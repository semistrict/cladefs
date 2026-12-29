# Build, Bazel, and Linker Policy

The user's rule (2026-12-07): **always use `bazel`** for building, testing, running, and linting (`bazel build`, `bazel test`, `bazel run`, `bazel build --config=clippy-cladefs`).
Direct `cargo` invocations (`cargo build`, `cargo check`, `cargo test`, `cargo nextest`, `cargo clippy`, `cargo run`) are banned.

## Keeping Cargo and Bazel in sync

Keep `Cargo.toml`/`Cargo.lock` and `BUILD.bazel`/`MODULE.bazel` in sync whenever adding or moving a crate, binary, test, or dependency (`_MEMBER_MANIFESTS` in `MODULE.bazel` for new workspace crates), since Bazel's `crate_universe` resolves Rust dependencies from `Cargo.toml`/`Cargo.lock`.
Common configs live in `.bazelrc` (`--config=clippy-cladefs`, `--config=madsim`, `--config=sim`, `--config=release`, `--config=musl-x86_64`, `--config=musl-aarch64`) and top-level bundles in `BUILD.bazel` (`//:release_bins`, `//:vmm_bins`, `//crates/...`, `//go/...`, `//scripts/...`).
A setting a build needs goes into `.bazelrc`, not a command line.

## Crate names: underscores

A crate of cladefs's own is named in lower case with underscores (`bucket_cell`, `local_cell`), and lives in the directory of that name in `crates/`: the name Rust code says (`use bucket_cell::Bucket`), so that one spelling finds a crate in code, manifests, Bazel labels and scripts (the user asked for a convention, 2026-11-27).
Commands keep their hyphens, whatever crate builds them: binaries (`cladefs-gc`) and examples.

`scripts/tests/test_crate_names.py` holds every cladefs crate to this convention (`HYPHENATED` is empty; no hyphenated crate may be added).

## Linkers (2026-12-09)

Every Linux build (glibc, static musl `x86_64`/`aarch64`, `madsim`, and `falsim`/`falsim-sancov`) links with **`lld`**.
This goes through `//tools/bazel:rust_lld` (`LINUX_LLD_LINK_DEPS`, which exposes `@rules_rust`'s hermetic `gcc-ld/ld.lld` to both glibc GCC and `toolchains_musl` cross-GCC) plus `build:linux --host_linkopt=-fuse-ld=lld` for Linux exec tools/proc-macros, which takes the system's `ld.lld`.
`scripts/host-packages.txt` installs it on hotbed and the test hosts, and in CI `.github/actions/bazel` alone does, for every Bazel job (no job lists it; board 17457).

GNU `ld.bfd` is single-threaded and OOMs constrained hosts (2–3 GiB RSS, >60 s per large link; board 16820), while `mold` does not support the `SECTIONS` linker script (`tools/bazel/falsim-cov.ld`) needed by `--config=falsim-sancov`.
`lld` is fast, uniform across every Linux target, and bundled hermetically with `rustc`.
macOS stays on Apple `ld`.
