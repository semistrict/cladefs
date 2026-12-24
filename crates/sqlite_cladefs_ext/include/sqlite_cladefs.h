/* Copyright 2026 The cladefs Authors. All rights reserved.
 * Use of this source code is governed by a BSD-style license that can be
 * found in the LICENSE file.
 *
 * libsqlite_cladefs_ext.so: SQLite cells of the host's cladefsd as a SQLite VFS, `cladefs`
 * (board 16879). Load the library into the program's SQLite (sqlite3_load_extension) to register
 * the VFS; link it, or find these functions in it, to grant it cells. A database opens by the name
 * a grant gives, alone:
 *
 *     file:NAME?vfs=cladefs
 *
 * Names are capabilities (board 16904): SQL reaches no cell but those whose names it is given,
 * whatever it ATTACHes. Give a name to no SQL but the connections that are to reach its cell.
 */
#ifndef SQLITE_CLADEFS_H
#define SQLITE_CLADEFS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* The bytes a name takes: 26 digits of base 32 (Crockford's, lower case) and a NUL. */
#define SQLITE_CLADEFS_NAME_BYTES 27

/* Boots the cladefs daemon this process embeds from the cladefsd configuration at `config` (its
 * TOML file, `cladefsd --config`'s): its disks, WAL, bucket and memory budget, and the sockets the
 * configuration names, its control socket among them, which the control functions below reach it
 * at. Its cells open in this process, with no connection, window or thread of their own: as a
 * process holding a database per object, thousands of them, needs. The process is that host's daemon then: no cladefsd serves the same disks. Once
 * a process. 0, or an errno: EINVAL (a path no C string, a configuration refused), EEXIST (this
 * process booted one already), EIO (the boot failed; its error logged). A cell it serves is
 * granted with sqlite_cladefs_grant_embedded. */
int sqlite_cladefs_boot(const char *config);

/* Grants the SQLite cell `cell` ("TENANT/CELL", base 32, as the daemon writes it), served by the
 * daemon listening at the VM socket `socket` (its tenant's), writing the name its database opens by
 * in `name` (`len` >= SQLITE_CLADEFS_NAME_BYTES): the name it was granted by, if it was.
 * 0, or an errno: EINVAL (an argument no C string, `cell` no cell), ERANGE (room too small), EIO. */
int sqlite_cladefs_grant(const char *socket, const char *cell, char *name, size_t len);

/* Grants an uploaded immutable version `cell` ("TENANT/CELL@VERSION", non-zero decimal version)
 * on the daemon at `socket` for strictly read-only opens, returning its capability name into `name`
 * (`len` >= SQLITE_CLADEFS_NAME_BYTES).
 *
 * Semantics:
 * - Requires no CreateCell / PlaceCell and no fencing token, writes nothing to the cell's head,
 *   and does not fence or signal an active writer on this host or another.
 * - Opens the exact immutable version through the daemon's shared `VersionReader` (protected while
 *   open by a reader pin the daemon renews; survives `DropVersions`, overwrites, and GC until the
 *   last reader closes).
 * - Open with `file:NAME?vfs=cladefs&mode=ro`. Writes fail with SQLITE_READONLY even if `mode=ro`
 *   is omitted.
 * 0, or an errno: EINVAL, ERANGE, EIO. */
int sqlite_cladefs_grant_readonly(const char *socket, const char *cell, char *name, size_t len);

/* sqlite_cladefs_grant_embedded's flag: the cell's commits are ordered as SQLite makes them, and
 * crash-durable once sqlite_cladefs_durable reports success (replicated to Peer WAL for
 * SQLITE_CLADEFS_WAL cells, or uploaded to the bucket for Ordered cells). Waits for different
 * cells can overlap. Acknowledge a commit only after its wait succeeds. */
#define SQLITE_CLADEFS_DEFERRED 1u

/* Grants, as sqlite_cladefs_grant does, the SQLite cell `cell` of the daemon this process embeds
 * (sqlite_cladefs_boot): its database opens in this process, with no connection, window or thread
 * of its own. `flags`: 0 or SQLITE_CLADEFS_DEFERRED. 0, or an errno as sqlite_cladefs_grant's,
 * EINVAL for a flag unknown too. */
int sqlite_cladefs_grant_embedded(const char *cell, uint32_t flags, char *name, size_t len);

/* Waits, on the embedded daemon's runtime, for the commits so far of the database open as `name`
 * (granted SQLITE_CLADEFS_DEFERRED) to be durable, then calls `done(arg, 0)`, or `done(arg, errno)`
 * if they failed: once, from a thread of the daemon's, so that `done` must not block, nor call
 * SQLite or these functions. 0 once the wait is started, or an errno, `done` never called: EINVAL
 * (`name` no C string, `done` NULL), ENOENT (no database open by it), EOPNOTSUPP (not granted
 * SQLITE_CLADEFS_DEFERRED; non-deferred SQLITE_CLADEFS_WAL cells wait for Peer WAL per commit,
 * while non-deferred Ordered cells only bound upload lag and require sqlite_cladefs_sync for crash
 * durability), ESRCH (no daemon embedded). */
int sqlite_cladefs_durable(const char *name, void (*done)(void *arg, int err), void *arg);

/* Takes back `name` (from `sqlite_cladefs_grant`, `sqlite_cladefs_grant_readonly`, or
 * `sqlite_cladefs_grant_embedded`): no database opens by it from then on; those open keep it.
 * 0, or ENOENT (no such name), EINVAL. */
int sqlite_cladefs_revoke(const char *name);

/* Holds open the cell granted as `name`, as a connection does: its database's connections that
 * close and open meanwhile find it open, never waiting for the daemon to let it go and open it
 * again (a cell whose commits wait for the host's WAL lets go only once they are uploaded). Blocks
 * while the cell opens: call it off any thread an async runtime drives, and the program's SQLite
 * then opens the database without waiting. Holding it again holds it still, once.
 * 0, or an errno: EINVAL (no C string), ENOENT (no such name granted), the daemon's refusal
 * (ESTALE: this host's copy of the cell is behind another writer's commits past its own; drop it,
 * sqlite_cladefs_drop, and take the cell again), else EIO. A copy merely behind the bucket is no
 * refusal: a cell opens as the bucket holds it, this host's commits after. */
int sqlite_cladefs_hold(const char *name);

/* Lets go of a hold sqlite_cladefs_hold took; the cell goes once its connections close too.
 * 0, or ENOENT (nothing held by that name), EINVAL, EIO. */
int sqlite_cladefs_release(const char *name);

/* Control of SQLite cells through the daemon's control API (board 16891), for a program that
 * speaks no gRPC. `control` is the daemon's control socket ([daemon].control_socket); a cell is
 * written "TENANT/CELL", base 32. Each call blocks, on a runtime and connection of its own: never
 * call one on a thread an async runtime drives. Each returns 0, or an errno: EINVAL (an argument no
 * C string or no cell, a flag unknown), ERANGE (room too small), EIO (the daemon not reached), or
 * the daemon's own. */

/* The bytes a cell's ID takes written: two 13-digit numbers of base 32, a slash and a NUL. */
#define SQLITE_CLADEFS_CELL_BYTES 28

/* Wait for the cell's commits to reach its durable volume (FSYNC_LEVEL_WAL) so they
 * survive a host crash. */
#define SQLITE_CLADEFS_WAL 1u
/* A flag of sqlite_cladefs_take: a cell whose head names another host's WAL is taken from what
 * the bucket holds, the commits only that WAL held lost. */
#define SQLITE_CLADEFS_DROP_WAL 2u

/* Makes a new SQLite cell of `tenant`, holding `capacity` bytes at most, writing its ID in `cell`
 * (`len` >= SQLITE_CLADEFS_CELL_BYTES). `flags`: SQLITE_CLADEFS_WAL. */
int sqlite_cladefs_create(const char *control, uint64_t tenant, uint64_t capacity, uint32_t flags,
                          char *cell, size_t len);

/* Takes the SQLite cell `cell` (non-zero cell ID; 0 fails with EINVAL) onto this host at the
 * placement whose fencing token is `token`, fencing its writer elsewhere; or places this host's
 * copy at `token`, if it has one. The caller is responsible for assigning each distinct placement
 * a strictly greater token than every earlier placement: a remote take with a strictly smaller
 * token (`token < head.token`) fails with ESTALE, while an equal token (`token == head.token`) is
 * accepted as an idempotent retry and can replace a previous writer if reused on another host.
 * A copy this host kept while another wrote the cell opens as the bucket holds the cell, its own
 * commits after them; one whose own commits another writer moved past (or placed below the bucket
 * head's token) refuses to open (ESTALE): drop it then. A copy here is placed without a look at
 * the WAL its head names: its opening refuses one another host's WAL holds (EBUSY, from
 * sqlite_cladefs_hold). Placing an existing non-WAL local copy with SQLITE_CLADEFS_WAL (without
 * SQLITE_CLADEFS_DROP_WAL) fails with ENOTSUP: drop the local copy first. With
 * SQLITE_CLADEFS_DROP_WAL, a copy here is dropped first, and the cell taken from the bucket, that
 * WAL's commits lost.
 * `flags`: SQLITE_CLADEFS_WAL, SQLITE_CLADEFS_DROP_WAL. */
int sqlite_cladefs_take(const char *control, const char *cell, uint64_t token, uint64_t capacity,
                        uint32_t flags);

/* Forks the SQLite cell `cell`, live on this host, as it is now, placed at `token`, writing the
 * fork's ID in `fork` (`len` >= SQLITE_CLADEFS_CELL_BYTES). `flags`: SQLITE_CLADEFS_WAL. */
int sqlite_cladefs_fork(const char *control, const char *cell, uint64_t token, uint32_t flags,
                        char *fork, size_t len);

/* Waits until the bucket holds every commit `cell` made before the call. A host letting a cell go
 * to another syncs it first: closing its database alone uploads nothing before the other may take
 * it. */
int sqlite_cladefs_sync(const char *control, const char *cell);

/* Deletes this host's copy of `cell`, the bucket's kept: what only the copy held goes with it.
 * EBUSY while a database is open on it. */
int sqlite_cladefs_drop(const char *control, const char *cell);

/* Deletes `cell`, its bucket's copy too; what its forks share stays theirs. */
int sqlite_cladefs_delete(const char *control, const char *cell);

#ifdef __cplusplus
}
#endif

#endif /* SQLITE_CLADEFS_H */
