# Vendored `prost` 0.14.4 + tokio-rs/prost#1340

Vendored from crates.io `prost` `0.14.4` and `prost-derive` `0.14.4` (Apache-2.0)
with [tokio-rs/prost#1340](https://github.com/tokio-rs/prost/pull/1340) (Support for
Unknown Fields, rebase of #574) applied.

## Why this fork exists

`cladefs` preserves unknown Protobuf fields verbatim when rewriting or copying stored
bucket and cell objects (storage format v13+). Upstream `prost` 0.14.4 skips and drops
unknown fields during decoding. Only `prost` and `prost-derive` are vendored because
cladefs's stored formats derive `prost::Message` directly on Rust structs with
`#[prost(unknown_fields)]`.

## Local adjustments on top of #1340

- `prost::UnknownFieldList::is_empty()` helper for checking whether unknown fields are present.
- `prost-derive` qualifies `Message` trait calls in the generated `unknown_fields` code
  via `#prost_path::Message::...` (so adding `#[prost(unknown_fields)]` does not introduce
  an unqualified method call), and rejects structs with more than one `#[prost(unknown_fields)]`
  field.
- Removed `benches/varint.rs` and `[[bench]]` from `prost/Cargo.toml` (unused benchmark).

## Dropping this fork

Once upstream `prost` merges #1340 and publishes a release:
1. Bump `prost` in the root `Cargo.toml` to that release.
2. Remove `[patch.crates-io]` entries for `prost` and `prost-derive` from `Cargo.toml`
   (and `scripts/firecracker-cargo.sh` / Bazel wiring in `MODULE.bazel` & `tools/bazel/`).
3. Delete `vendor/prost/`.
4. Regenerate `Cargo.lock`, `vendor/firecracker.lock`, and `MODULE.bazel.lock`.
