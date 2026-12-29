# libmachine: The Library VMM for the Mac Beside Firecracker

`crates/libmachine` (with `libmachine_agent`, `libmachine_firecracker` and `machined`) is a VMM linked into its caller's process on Hypervisor.framework, imported from `semistrict/libmachine` on 2026-11-26 (board 13054) and cut down on 2026-11-27 (the user, board 14519) to what the Mac path needs: cladefs's guests on an Apple Silicon Mac (`crates/libmachine_firecracker`, a Firecracker-compatible VMM on libmachine, which cladefs's guest tests run as `CLADEFS_FIRECRACKER`; DAX included), and a Mac build worker's VMM (`crates/machined`, whose calls its client makes are `CreateMachine`, `StartMachine`, `GetMachine`, `ListMachines`, `DeleteMachine` and `StreamConsole`).

The KVM and x86-64 backend, suspension, the `Sandbox` layer and the Python bindings are gone: Firecracker is the production VMM on Linux, and what the two share lives once, in crates of this workspace (`virtio_extent`, the guest kernel).
Its architecture (doc-30) and the decisions it made before (doc-31) are retired documents, which `docs/design/README.md` says how to read.
Its tasks are `tag.libmachine=yes` on the board; those from its Backlog carry `libmachine=TASK-N`, never cited as `TASK-N` (cladefs's own numbers): cite them by board ID.

## Rules

- **Formats are not frozen** (the user, 2026-11-26): libmachine's snapshot files and its agent's wire protocol stay outside `formats/`.
  Each changes outright when the design is better, with its version bumped; the new code refuses every other version by name, with no migration, conversion or dual reader.
  `machined`'s API is held to its client's by `go/compat.sh`.
- **Guest code in tests is assembly, never raw bytes:** Rust tests and examples use dynasm.
- **Guests.**
  Its tests boot cladefs's arm64 kernel and a small initramfs with libmachine's agent (`crates/libmachine/scripts/arm64-guest.sh` builds both on Linux and fetches them into `target/arm64-guest`); a test that needs the guest skips itself with a note, and `scripts/test.sh`'s `hvf` part fails on any such note.
- **Tests run on a Mac:** Bazel signs each executable that uses the hypervisor with its entitlement (`hvf_entitlement = True`, `tools/bazel/rust.bzl`).
  A process has one HVF VM, so the tests take turns.
- **Tenancy.**
  One libmachine process may run VMs for several tenants (doc-30, "Security and tenancy"), unlike Firecracker's one jailed VM per process: an accepted risk, its callers' choice.
