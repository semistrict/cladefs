---
id: doc-28
title: 'Format versions: one version per family, refused by name'
type: specification
created_date: '2026-11-23 12:00'
updated_date: '2026-12-22 10:30'
---
# Format versions: one version per family, refused by name

cladefs is not in production yet (the user, 2026-12-22). There is no backwards compatibility
across stored formats, network protocols, configuration, or CLI.

## The rule

1. **One version per family.** Each format family (bucket layout, bucket events, cell directories,
   cell records, ephemeral hosts, extent frames, block devices, local WAL, KMS backends,
   Firecracker snapshot extent state) declares a single version using `formats::Format`:

   ```rust
   pub const FORMAT: formats::Format = formats::Format::new("cell directory", 22);
   ```

   Every reader checks the version through `Format::check`, accepting that version alone and
   refusing any other (older or newer) by name (`formats::Refused`).
2. **Changing a format raises its version.** When a stored format changes, bump the family's
   version and `formats::STORAGE`. Do not keep converters, dual decoders, fallback readers,
   deprecated proto fields, or accepted-but-ignored config keys.
3. **Bucket metadata warns at startup, does not block.** Each bucket's `metadata.json`
   (`bucket_cell::metadata`) records `storage_versions`, the storage versions that have written to
   the bucket, and appends `formats::STORAGE` on `ensure_formatted`. When a build starts against a
   bucket that lists storage versions other than `formats::STORAGE`, `metadata::check` and
   `metadata::ensure_formatted` log a warning and still open the bucket: new cells work normally
   while old cells fail hard with `formats::Refused` when read. Only foreign (non-cladefs) or
   corrupt `metadata.json` is refused at open (`metadata::Refusal`).
4. **Network protocols and peers match exactly.** The VM-to-daemon wire protocol (`wire::VERSION`),
   peer gRPC format checks (single-version `proto::Formats`, exact equality), and control API
   require all nodes, daemons, and VM processes to run the same build. Upgrade the fleet together.
5. **Inspecting a bucket.** `cladefsctl formats` prints the bucket's `storage_versions` alongside
   this build's `formats::STORAGE`.
