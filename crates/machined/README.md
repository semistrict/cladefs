# machined

The multi-VM server for CladeFS (board 13467): one process running many microVMs — **Firecracker** on Linux (KVM) or **libmachine** (`crates/libmachine`) on arm64 macOS (Hypervisor.framework) — managed over `machined.v1.Machined` ([`proto/machined/v1/machined.proto`](proto/machined/v1/machined.proto)).
It embeds cladefs's extent daemon, one per process, shared by its machines (`libcladefs`, board 13471), and serves that daemon's `cladefs.cladefsd.v1.Cladefsd` (and its health service) on the same endpoint, so that one endpoint manages both cells and machines.
Every machine boots from a `Kind::Disk` cell (board 13992): its `root`, XFS-DAX on `/dev/vext0` (`root=/dev/vext0 rootfstype=xfs rootflags=dax=always rw rootwait`); `CreateCell`, `ImportImage` and `ForkCell` of the Cladefsd service make one, and a cell is one machine's at a time.

## Linux Firecracker density & lifecycle features

On Linux, `machined` spawns each Firecracker process (`--api-sock`, `--enable-pci`) inside an isolated per-VM protection domain with zero wrapper helper processes per VM and enables the full CladeFS high-density stack out of the box:

- **Per-VM process isolation (`--vm-uid-base`, default `100000`):** every Firecracker process runs under its own unique unprivileged `(uid, gid)` pair (distinct from `machined` and every sibling VM), `CLONE_NEWNS` + `pivot_root` + `umount2(MNT_DETACH)` root containing only its own staged sockets/devices/artifacts, `CLONE_NEWPID`, `CLONE_NEWIPC`, `CLONE_NEWUTS`, and `CLONE_NEWNET`, `PR_SET_NO_NEW_PRIVS`, `RLIMIT_CORE=0`, `PR_SET_PDEATHSIG(SIGKILL)`, cleared environment, and a cell-scoped `cladefsd` Unix socket (`0600`, owned by the VM's UID/GID).
  Fails hard if `machined` lacks root privileges rather than silently running unisolated.
- **Per-VM cgroup v2 leaf (`--cgroup-base`, default `/sys/fs/cgroup/machined-vms`):** places every Firecracker child into its own leaf cgroup v2 outside `machined`'s own cgroup with `+memory` enabled before `InstanceStart` / `/snapshot/load`, so that the memory governor of `machined`'s embedded `cladefsd` sees each VM's own memory pressure, and may count the VM in when it has the kernel move cold memory to zram.
- **XFS-DAX `F_DISK` + `Mappings` memory backend:** attaches the root cell via `PUT /cladefs/root` (`disk: true`, vsock `stream` on port `0x4658_0000`) paired with a backend-served `PUT /pmem/root` sized to the disk cell (or `root_dax_window_bytes`), backed by either a caller-supplied `memory_backend_socket` or an automatically managed host-local ephemeral `Kind::Memory` cell.
  The guest's RAM must hold what its `virtio_extent` driver pins for the windows at probe (about 35 MiB a TiB) twice over (board 17376); a host whose KVM has no TDP MMU (`kvm.tdp_mmu`, `kvm_intel.ept`, `kvm_amd.npt`) takes at most 512 GiB of windows a VM, as does any guest that can see VMX or SVM, including on restore.
  The snapshot sidecar records the windows so a restore checks them before Firecracker loads it (board 17371).
- **Virtio-balloon (`balloon: true`):** configures `free_page_reporting: true`, `deflate_on_oom: true`, `stats_polling_interval_s: 0` (zero idle polling wakeups).
- **Zero-thread userspace networking (`Network`):** creates a point-to-point TAP interface per networked VM (no host bridge, no IP allocation, no nftables/iptables mutation) pumped by a single Tokio `AsyncFd` + `epoll` task running `machine_net` (`10.0.2.2/30`, gateway/DNS/loopback `10.0.2.1`, ordered `EgressRule` enforcement) — identical semantics to macOS and safe for restoring many VMs from a single snapshot without IP/MAC collisions.
- **Pause, snapshot, cold-park, live migration, and restore:** `PauseMachine`, `ResumeMachine`, `SnapshotMachine`, `ReleaseMachineCells` / `ReopenMachineCells` (`PATCH /cladefs/root`) and `RestoreMachine`.
  A snapshot persists guest RAM into the memory cell of a caller-owned `memory_backend_socket` (`ServeMemory`) and needs one: a machine on the ephemeral memory cell machined manages is refused, and so is `memory_path`, a flat file of the RAM, which macOS alone takes.
  `SnapshotMachine` writes `<snapshot_path>.machined-meta.json` beside the snapshot, whose CPU fingerprint, DAX windows and network `RestoreMachine` checks before any vCPU resumes.
- **Nested KVM (Linux x86_64)** requires `nested_virtualization: true`, an empty `cpu_template`, and host KVM support.
  Root and extra DAX windows together may total at most 512 GiB, including windows inferred from cell capacities.
  Firecracker cannot save nested vCPU state, so machined refuses snapshots of these guests.
  Restores retain the recorded exposure.
  `disable_pause_exits: true` stops the host's KVM from exiting at such a guest's `PAUSE`s, for nested guests that need an exit at each of their own: on AMD, KVM before Linux 7.1 lifts some of those when it schedules the vCPU back in.
- **Portable CPU templates (`MachineSpec.cpu_template`):**
  - Unset (`""`): host passthrough, whose snapshots restore only on a host of the same `vendor_id:cpu_family:model:stepping`.
    On x86_64 a `PUT /cpu-config` clears VMX and SVM alone, as a guest that sees them would make KVM allocate ~10 bytes of host memory a page of every DAX window, outside every budget (board 17371).
  - `"auto"` (`"x86-64-v3"` on x86_64, `"armv8.0"` on aarch64), `"x86-64-v3"`, `"x86-64-v2"` or `"armv8.0"`: a baseline applied by `PUT /cpu-config`, which masks what CPU generations differ in (AVX-512, PCID, LA57, RDSEED, XSAVES/CET) and clamps addresses to 42 bits physical and 48 virtual.
    A Firecracker static template (`"T2A"`, `"T2CL"`, `"T2S"`, `"T2"`, `"C3"`, `"V1N1"`) goes by `PUT /machine-config`.
  - With a template, the CPU fingerprint names the vendor and the template, not the model, so a machine migrates between CPU generations of one vendor (AMD Zen+ family 23 ↔ Zen 4 family 25 ↔ Zen 5 family 26) and keeps its fingerprint over several migrations.
    `RestoreMachine` checks that the target host's KVM supports the template.
    `vendor/firecracker` skips an unsupported MSR saved as zero (`MSR_IA32_SPEC_CTRL` and `MSR_IA32_XSS` of Zen 4/5, restored on Zen+) and fails on any other.

## Running it

```sh
# Linux (Bazel)
bazel build //crates/machined:machined //vendor:firecracker
machined --images /var/lib/machined/images --state /run/machined \
    --firecracker bazel-bin/vendor/firecracker \
    --socket /run/machined.sock

# macOS: both signed, side by side in bazel-bin/crates/machined/signed
bazel build //crates/machined:machined //crates/machined:machined-vm
machined --images /var/lib/machined/images --state /var/lib/machined/state \
    --socket /run/machined.sock
```

- `--images DIR`: where kernels and initramfses are.
  A machine's `Boot` names them relative to it; nothing outside it boots (no `..`, no absolute path, no symbolic link out of it).
- `--state DIR`: machined's own directory, made mode 0700: its machines' vsock sockets (and Firecracker API sockets/logs on Linux).
  Short: the vsock sockets' paths under it must fit a Unix socket's (about 100 bytes); machined refuses to start otherwise.
  What an earlier machined left there goes as it starts.
- `--helper PATH` (alias `--firecracker`): the VMM binary (`firecracker` on Linux, defaulting to beside `machined`, `PATH`, or `/usr/local/bin/firecracker`; `machined-vm` beside `machined` on macOS).
- `--cgroup-base PATH` (Linux only): base directory under `/sys/fs/cgroup` for per-VM cgroup v2 leaves (defaults to `/sys/fs/cgroup/machined-vms`).
  Placement fails hard by default so that no VM silently runs where `cladefsd`'s memory governor can't tell its memory pressure; pass `--allow-ungoverned-cgroup` to opt out in unprivileged dev/test environments.
- `--vm-uid-base UID` (Linux only): base unprivileged UID/GID for per-VM isolated Firecracker processes (defaults to `100000`, allocating a unique `(uid, gid)` per live VM).
- `--cladefs-config FILE`: the daemon's configuration, cladefsd's TOML (`cladefsd --config`): its disks, bucket, KMS and memory budget.
  Unless given (or `--cladefs-socket` is given), one local disk in `<state>/cladefs` with a bucket of files there and a master key of its own (`<state>/cladefs/master.key`, made once): a developer's machine's.
  `<state>/cladefs` outlives machined's restarts, as cells do.
  Mutually exclusive with `--cladefs-socket`.
- `--cladefs-socket PATH`: connect as a secondary client to an already-running external `cladefsd` control gRPC Unix socket (such as `CladeFS.app`'s `~/.cladefs/cladefsd.sock`) instead of embedding `cladefsd`.
  Mutually exclusive with `--cladefs-config`.
  In this mode `machined.sock` serves `machined.v1.Machined` and its own `grpc.health.v1.Health` (callers dial `--cladefs-socket` directly for `Cladefsd` RPCs), attaches per-VM cell-scoped sockets via `Cladefsd.ServeVmCells`, refuses to start unless `--cladefs-socket` reports `SERVING`, and watches `Health/Watch` so that as soon as the external daemon begins draining or exits, machined stops every running VM and exits cleanly.
- `--socket PATH`: serve on a Unix socket, and/or
- `--tcp ADDR --tls-cert PEM --tls-key PEM --tls-client-ca PEM`: serve on TCP with mutual TLS.

SIGTERM or SIGINT stops it: it stops serving, stops every machine, and exits.
Machines are its process's: they outlive their callers' connections (a VM manager that restarts lists what runs and takes it up), not machined (board 13492).

Each machine's VM runs in a process of its own, which machined, the long-lived daemon with the API, starts at each machine start: Firecracker on Linux, and on macOS `machined-vm` (board 13460), from beside machined's own binary (`--helper` names another), which machined speaks to over the helper's standard input (`src/helper/wire.rs`, this build's alone).
machined keeps no VM itself: as many machines run as the host takes, on Hypervisor.framework too (one VM per process); a VM process that dies ends its machine (FAILED, saying how the process ended) while machined and the others run on; and they end with machined.
`Machine.pid` is a running machine's VM process.

`machined-vm` must be signed with the hypervisor entitlement, as its Bazel target is (`hvf_entitlement = True`).

## Who may call it

- **The Unix socket** is served as cladefsd's control API is: mode 0600 from the moment it exists, whatever the umask, so only machined's user can connect; and each caller's peer credentials are checked as it connects: a caller that is neither machined's user nor root is disconnected at once.
  A path already there fails the start.
- **TCP** is served with mutual TLS only: callers present a certificate of the client CA given (`--tls-client-ca`), or the handshake fails.
  There is no TCP in the clear.
- Every caller may do everything: the API is for the host's VM manager.
  What a request asks is checked once, as it enters (`src/checks.rs`): names, paths, sizes, counts and limits, refused with INVALID_ARGUMENT.

## The API

The .proto describes every call.
A machine is CREATED from a spec, RUNNING once its vCPUs run, and a stopped one boots afresh when started again.
`StreamConsole` serves a machine's console from an offset: its last 1 MiB is kept, across starts.

A guest's agent (a VM manager's, as hotbed's guestd) is reached through the machine's **vsock socket** (`Machine.vsock_socket`), which speaks Firecracker's vsock protocol, so that a client written for Firecracker's works unchanged: connect, send `CONNECT <port>\n`, read `OK <port>\n`, and the stream is the guest's port's; the guest's connections to a port of the spec's `vsock_listen_ports` go to the Unix socket `<vsock_socket>_<port>`, if one listens there.
A Unix socket, not a gRPC stream: the clients VM managers have for Firecracker work as they are, nothing frames each byte, a connection lives apart from any call, and its access is the API socket's (mode 0600 in a mode-0700 directory, peer credentials checked).

Errors are gRPC statuses (the .proto's header says which); the API only grows (`go/compat.sh` holds it to the last build's with `buf breaking`).

## Clients

- **Go:** `github.com/semistrict/cladefs/go/machined/v1` (`go/machined/v1`), generated by buf (`go/generate.sh`, which lints the .proto first with `crates/machined/proto/buf.yaml`).
- **Rust:** `machined::client` (`connect_unix`, or `MachinedClient` over any tonic channel).

## What a hotbed node on a Mac still needs

hotbed's Mac worker runs each workspace as a machine of machined's, calling `CreateMachine`, `StartMachine`, `GetMachine`, `ListMachines`, `DeleteMachine` and `StreamConsole`.
Beyond what machined offers: port forwards into the guest (board 13486), and machines that outlive a machined restart (board 13492).
hotbed's guestd comes in the initramfs (`Boot.initramfs`).
