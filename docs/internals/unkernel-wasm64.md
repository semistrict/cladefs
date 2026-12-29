# unkernel Guests: Pure Wasm64, Fused With the Kernel

The user's rule (2026-12-17, board 18844): no guest program of cladefs's runs under unkernel's aarch64 emulator, `kwemu`, neither its interpreter nor its JIT.
Every unkernel helper (`cladefs-unkernel-dax`, `unkernel-fs-hardened`) runs a **fused guest** (`docs/glossary.md`), built the way `semistrict/rekernel` builds its unikernels:

1. The program is compiled to `wasm64-unknown-linux-musl` against `gpl/unkernel`'s wasm64 musl (`unikernel/`); Rust's std for that target is built from the toolchain's own rust-src (`//tools/rust_wasm64`, `tools/bazel/rust_wasm64.bzl`).
2. It is linked into the Linux `arch/wasm` kernel in its unikernel mode (`CONFIG_KW_UNIKERNEL`, SMP), so a system call is a direct call to `kw_sys_<name>` (with lazy `libuk_dynsys.a` fallback only for runtime-variable `syscall(nr, ...)`).
3. `wasm2c` compiles the fused module ahead of time, with ThinLTO and PGO, and cladefs's host (`gpl/host`) runs it, each CPU a thread with an instance of its own over the one memory.

The one guest program is `cladefs-guest` (`crates/cladefs_guest`): `lisafsd`, `9pd` and `nfsd` are its subcommands, each a crate's `daemon::run`, so that one kernel serves all three (`//gpl:cladefs-guest-wasm`).
Nothing builds `kwemu`; `scripts/tests/test_no_kwemu.py` refuses its return to a build rule, a configuration, CI or a script.

An emulator costs every operation a tenant makes an Arm interpreter's work, and a JIT would generate code at run time inside the process meant to hold a compromised guest.

## Constraints

- **No aarch64 guest.**
  Don't build a guest program with `--config=musl-aarch64`, give a helper an initramfs, or enable `kwemu` in a kernel config.
  A guest that needs a program gets it compiled for wasm64 and fused in, as a subcommand of `cladefs-guest` or a program of its own.
- **No tool binaries in a guest.**
  Guests serve ext4 (the user, 2026-12-26: everything is ext4), as a VM's disks are.
  XFS disks made before still open, in VMs and exports, with a warning in the daemon's log, but nothing tests them and no patch is kept for them (the user, 2026-12-28).
  An ext4 is made by stamping a template on the host (`crates/cladefs_fskit/src/ext4_seed.bin`, which `scripts/ext4-seed.py` makes) and growing it in the guest (`EXT4_IOC_RESIZE_FS`), as rekernel does with XFS, never by `mke2fs`.
- **A bump is checked under the sanitizers.**
  Each `--config=unkernel-*` compiles the fused module differently, so a change to `gpl/`, its submodules or their toolchain runs `//gpl:fused_diff_test` and `//gpl:fused_ext4_fuzz_test` under `unkernel-tsan` and `unkernel-asan` (CI's `unkernel-sanitizers`), never `unkernel-fast` alone.
- **A guest's threads run on every CPU.**
  unkernel's unikernel pins a program's threads to their creator's CPU only when `__uk_cow_start` is defined (for rekernel's process-per-CPU COW fork); cladefs's host runs a thread per CPU over shared memory and leaves `__uk_cow_start` undefined, so `gpl/unkernel` spreads new threads over all online CPUs with a per-CPU `kw_uk_tls` global.
