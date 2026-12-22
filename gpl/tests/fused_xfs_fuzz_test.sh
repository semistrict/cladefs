#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
# Copyright 2026 The cladefs Authors. All rights reserved.
#
# Fuzzing suite for the fused wasm64 SMP unikernel:
#   1. Hostile guest-syscall fuzzer (--hostile-syscalls) on 1 and 4 CPUs under --sandbox.
#   2. Multi-CPU (4 threads / 4 CPUs) concurrent XFS + reflink CoW snapshot workload fuzzer
#      with clean unmount, host `xfs_repair -n`, and `ro,norecovery` byte-for-byte verification.
#   3. Random SIGKILL crash-point fuzzing on clean XFS: kill mid-workload -> journal replay ->
#      `xfs_repair -n` -> `ro,norecovery` verify of every fsynced CoW snapshot + seed file.
#   4. Corrupted / hostile XFS image fuzzing: mutate superblock, AG headers, btrees, refcountbt,
#      log, and extent blocks; boot under --sandbox --watchdog 15 and assert bounded failure
#      (zero hangs, zero host ASan/SIGSEGV/SIGABRT).
#
#   fused_xfs_fuzz_test.sh FUSED_BIN [--no-sandbox]
set -euo pipefail

fused_bin="$1"
sandbox_flag=(--sandbox)
if [[ "${2:-}" == "--no-sandbox" ]]; then
    sandbox_flag=()
fi

mkfs_xfs="$(command -v mkfs.xfs || true)"
xfs_repair="$(command -v xfs_repair || true)"
for d in /usr/sbin /sbin; do
    [[ -n "$mkfs_xfs" ]] || [[ ! -x "$d/mkfs.xfs" ]] || mkfs_xfs="$d/mkfs.xfs"
    [[ -n "$xfs_repair" ]] || [[ ! -x "$d/xfs_repair" ]] || xfs_repair="$d/xfs_repair"
done
if [[ -z "$mkfs_xfs" || -z "$xfs_repair" ]]; then
    echo "missing mkfs.xfs or xfs_repair (xfsprogs)" >&2
    exit 1
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

base_seed="${CLADEFS_TORTURE_SEED:-0}"
hostile_ops="${CLADEFS_HOSTILE_OPS:-2000}"
abi_torture_secs="${CLADEFS_ABI_TORTURE_SECS:-3}"
fuzz_seeds="${CLADEFS_XFS_FUZZ_SEEDS:-1 2}"
fuzz_ops="${CLADEFS_XFS_FUZZ_OPS:-150}"
crash_rounds="${CLADEFS_XFS_CRASH_ROUNDS:-3}"
corrupt_cases="${CLADEFS_XFS_CORRUPT_CASES:-16}"

# ---- Part 1: Hostile guest-syscall fuzzer (1 and 4 CPUs) ----
if [[ "$hostile_ops" -gt 0 ]]; then
    for cpus in 1 4; do
        out="$work/hostile-c$cpus.out"
        err="$work/hostile-c$cpus.err"
        if ! timeout 60 "$fused_bin" --mem 256 --cpus "$cpus" --watchdog 45 "${sandbox_flag[@]}" \
            -- --hostile-syscalls --seed "$((base_seed + 100 + cpus))" --ops "$hostile_ops" >"$out" 2>"$err"; then
            echo "FAILED: hostile-syscalls cpus=$cpus" >&2
            cat "$err" >&2
            tail -40 "$out" >&2
            exit 1
        fi
        tr -d '\r' <"$out" | grep -q "^HOSTILE-SYSCALLS-OK " || {
            echo "MISSING HOSTILE-SYSCALLS-OK (cpus=$cpus)" >&2
            cat "$err" >&2
            tail -40 "$out" >&2
            exit 1
        }
    done
fi

# ---- Part 1b: Oversubscribed multi-CPU ABI/futex/mmap/pthread/signal torture ----
if [[ "$abi_torture_secs" -gt 0 ]]; then
    out="$work/abi-torture.out"
    err="$work/abi-torture.err"
    t_watchdog=$((abi_torture_secs + 60))
    t_timeout=$((abi_torture_secs + 90))
    if ! timeout "$t_timeout" "$fused_bin" --mem 256 --cpus 4 --watchdog "$t_watchdog" "${sandbox_flag[@]}" \
        -- --abi-torture --seed "$((base_seed + 200))" --secs "$abi_torture_secs" --threads 6 \
        >"$out" 2>"$err"; then
        echo "FAILED: abi-torture secs=$abi_torture_secs" >&2
        cat "$err" >&2
        tail -40 "$out" >&2
        exit 1
    fi
    tr -d '\r' <"$out" | grep -q "^ABI-TORTURE-OK " || {
        echo "MISSING ABI-TORTURE-OK" >&2
        cat "$err" >&2
        tail -40 "$out" >&2
        exit 1
    }
    if command -v taskset >/dev/null 2>&1; then
        # Force heavy host-level preemption across 4 vCPUs (exposes SMP wake/clone races).
        p_secs=$(( abi_torture_secs < 4 ? abi_torture_secs : 4 ))
        p_out="$work/abi-torture-preempt.out"
        p_err="$work/abi-torture-preempt.err"
        if ! timeout "$((p_secs + 60))" taskset -c 0 "$fused_bin" --mem 256 --cpus 4 \
            --watchdog "$((p_secs + 40))" "${sandbox_flag[@]}" \
            -- --abi-torture --seed "$((base_seed + 201))" --secs "$p_secs" --threads 6 \
            >"$p_out" 2>"$p_err"; then
            echo "FAILED: abi-torture (taskset -c 0 preempted) secs=$p_secs" >&2
            cat "$p_err" >&2
            tail -40 "$p_out" >&2
            exit 1
        fi
        tr -d '\r' <"$p_out" | grep -q "^ABI-TORTURE-OK " || {
            echo "MISSING ABI-TORTURE-OK (preempted)" >&2
            cat "$p_err" >&2
            tail -40 "$p_out" >&2
            exit 1
        }
    fi
fi

# ---- Part 1c: Un-munmap'd writable MAP_SHARED persistence across PID 1 exit ----
ef_img="$work/exit-flush.img"
truncate -s 320M "$ef_img"
"$mkfs_xfs" -q -f -m reflink=1 "$ef_img"
if ! timeout 45 "$fused_bin" --mem 256 --cpus 2 --watchdog 30 "${sandbox_flag[@]}" \
    --disk "$ef_img" -- --xfs-exit-flush /dev/wda >"$work/ef1.out" 2>"$work/ef1.err"; then
    echo "FAILED: xfs-exit-flush write" >&2
    cat "$work/ef1.err" >&2
    tail -40 "$work/ef1.out" >&2
    exit 1
fi
if ! timeout 45 "$fused_bin" --mem 256 --cpus 2 --watchdog 30 "${sandbox_flag[@]}" \
    --disk "$ef_img" -- --xfs-exit-flush-verify /dev/wda >"$work/ef2.out" 2>"$work/ef2.err"; then
    echo "FAILED: xfs-exit-flush verify" >&2
    cat "$work/ef2.err" >&2
    tail -40 "$work/ef2.out" >&2
    exit 1
fi
tr -d '\r' <"$work/ef2.out" | grep -q "^XFS-EXIT-FLUSH-OK" || {
    echo "MISSING XFS-EXIT-FLUSH-OK" >&2
    cat "$work/ef2.err" >&2
    tail -40 "$work/ef2.out" >&2
    exit 1
}
"$xfs_repair" -n "$ef_img" >"$work/ef-repair.out" 2>&1 || {
    echo "FAILED: xfs_repair -n after exit-flush" >&2
    cat "$work/ef-repair.out" >&2
    exit 1
}
rm -f "$ef_img"

# ---- Part 2: Multi-CPU (4 threads / 4 CPUs) concurrent XFS + CoW snapshot fuzzer ----
base_img="$work/base-populated.img"
for seed in $fuzz_seeds; do
    img="$work/fuzz-s$seed.img"
    truncate -s 320M "$img"
    "$mkfs_xfs" -q -f -m reflink=1 "$img"

    out="$work/fuzz-rw-s$seed.out"
    err="$work/fuzz-rw-s$seed.err"
    if ! timeout 120 "$fused_bin" --mem 256 --cpus 4 --watchdog 90 "${sandbox_flag[@]}" \
        --disk "$img" -- --xfs-fuzz /dev/wda --seed "$seed" --ops "$fuzz_ops" --threads 4 \
        >"$out" 2>"$err"; then
        echo "FAILED: xfs-fuzz clean seed=$seed" >&2
        cat "$err" >&2
        tail -60 "$out" >&2
        exit 1
    fi
    tr -d '\r' <"$out" | grep -q "^XFS-FUZZ-OK " || {
        echo "MISSING XFS-FUZZ-OK seed=$seed" >&2
        cat "$err" >&2
        tail -60 "$out" >&2
        exit 1
    }

    if ! "$xfs_repair" -n "$img" >"$work/repair.out" 2>&1; then
        echo "FAILED: xfs_repair -n after clean xfs-fuzz seed=$seed" >&2
        cat "$work/repair.out" >&2
        exit 1
    fi

    vout="$work/fuzz-ro-s$seed.out"
    verr="$work/fuzz-ro-s$seed.err"
    if ! timeout 90 "$fused_bin" --mem 256 --cpus 4 --watchdog 60 "${sandbox_flag[@]}" \
        --disk "$img:ro" -- --xfs-fuzz-verify /dev/wda --seed "$seed" --ops "$fuzz_ops" --threads 4 \
        >"$vout" 2>"$verr"; then
        echo "FAILED: xfs-fuzz-verify clean seed=$seed" >&2
        cat "$verr" >&2
        tail -60 "$vout" >&2
        exit 1
    fi
    tr -d '\r' <"$vout" | grep -q "^XFS-FUZZ-VERIFY-OK " || {
        echo "MISSING XFS-FUZZ-VERIFY-OK seed=$seed" >&2
        cat "$verr" >&2
        tail -60 "$vout" >&2
        exit 1
    }

    if [[ ! -f "$base_img" ]]; then
        mv "$img" "$base_img"
    else
        rm -f "$img"
    fi
done

# ---- Part 3: Random SIGKILL crash-point fuzzing on clean XFS ----
for r in $(seq 1 "$crash_rounds"); do
    cseed=$((1000 + r))
    cimg="$work/crash-$r.img"
    truncate -s 320M "$cimg"
    "$mkfs_xfs" -q -f -m reflink=1 "$cimg"

    cout="$work/crash-$r.out"
    cerr="$work/crash-$r.err"
    "$fused_bin" --mem 256 --cpus 4 --watchdog 60 "${sandbox_flag[@]}" \
        --disk "$cimg" -- --xfs-fuzz /dev/wda --seed "$cseed" --ops 300 --threads 4 \
        >"$cout" 2>"$cerr" &
    pid=$!
    # Stagger kill delays (120ms, 220ms, 350ms, ...) to hit mid-commit / mid-CoW states.
    delay_ms=$((120 + (r - 1) * 110))
    python3 -c "import time; time.sleep($delay_ms / 1000.0)"
    kill -9 "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true

    # Replay XFS journal via RW mount + clean unmount.
    rout="$work/replay-$r.out"
    rerr="$work/replay-$r.err"
    if ! timeout 60 "$fused_bin" --mem 256 --cpus 2 --watchdog 45 "${sandbox_flag[@]}" \
        --disk "$cimg" -- --xfs-replay /dev/wda >"$rout" 2>"$rerr"; then
        echo "FAILED: xfs-replay after SIGKILL round=$r" >&2
        cat "$rerr" >&2
        tail -60 "$rout" >&2
        exit 1
    fi
    tr -d '\r' <"$rout" | grep -q "^XFS-REPLAY-OK$" || {
        echo "MISSING XFS-REPLAY-OK round=$r" >&2
        cat "$rerr" >&2
        tail -60 "$rout" >&2
        exit 1
    }

    if ! "$xfs_repair" -n "$cimg" >"$work/crepair.out" 2>&1; then
        echo "FAILED: xfs_repair -n after SIGKILL replay round=$r" >&2
        cat "$work/crepair.out" >&2
        exit 1
    fi

    vout="$work/cverify-$r.out"
    verr="$work/cverify-$r.err"
    if ! timeout 60 "$fused_bin" --mem 256 --cpus 4 --watchdog 45 "${sandbox_flag[@]}" \
        --disk "$cimg:ro" -- --xfs-fuzz-verify /dev/wda --seed "$cseed" --ops 300 --threads 4 \
        >"$vout" 2>"$verr"; then
        echo "FAILED: xfs-fuzz-verify after SIGKILL round=$r" >&2
        cat "$verr" >&2
        tail -60 "$vout" >&2
        exit 1
    fi
    tr -d '\r' <"$vout" | grep -q "^XFS-FUZZ-VERIFY-OK " || {
        echo "MISSING XFS-FUZZ-VERIFY-OK after SIGKILL round=$r" >&2
        cat "$verr" >&2
        tail -60 "$vout" >&2
        exit 1
    }
    rm -f "$cimg"
done

# ---- Part 4a: Targeted CRC-valid AG header verifier regression checks ----
# Verify that XFS structural verifiers (not just CRC32C) actively reject crafted AG headers
# (AGI seqno/level, AGF seqno, AGFL seqno) with EFSCORRUPTED/EUCLEAN and zero guest panics.
# This catches broken verifier return tokens (e.g. __this_address == NULL) even in non-debug builds.
if [[ "$corrupt_cases" -gt 0 ]]; then
    # Each entry: kind:mode:expected_buf_ops_name
    for spec in "agi_seqno:ro:xfs_agi" "agi_level:ro:xfs_agi" "agf_seqno:rw:xfs_agf" "agfl_seqno:rw:xfs_agfl"; do
        IFS=: read -r kind mode expected_ops <<< "$spec"
        bad="$work/targeted-${kind}.img"
        cp --sparse=auto "$base_img" "$bad"
        python3 - "$bad" "$kind" <<'PY'
import struct, sys

path, kind = sys.argv[1], sys.argv[2]

CRC32C_TABLE = []
for i in range(256):
    c = i
    for _ in range(8):
        c = (c >> 1) ^ 0x82F63B78 if (c & 1) else (c >> 1)
    CRC32C_TABLE.append(c)


def xfs_crc32c(data: bytes, crc_off: int) -> int:
    crc = 0xFFFFFFFF
    end = crc_off + 4
    for idx, b in enumerate(data):
        if crc_off <= idx < end:
            b = 0
        crc = CRC32C_TABLE[(crc ^ b) & 0xFF] ^ (crc >> 8)
    return crc ^ 0xFFFFFFFF


# (sector_index, magic, crc_off, field_off, value_fn)
TARGETS = {
    "agi_seqno":  (2, b"XAGI", 0x138, 0x08, lambda agno, agcount: (agno + 1) % max(agcount, 2)),
    "agi_level":  (2, b"XAGI", 0x138, 0x18, lambda agno, agcount: 99),
    "agf_seqno":  (1, b"XAGF", 0xD8,  0x08, lambda agno, agcount: (agno + 1) % max(agcount, 2)),
    "agfl_seqno": (3, b"XAFL", 0x20,  0x04, lambda agno, agcount: (agno + 1) % max(agcount, 2)),
}
sec_idx, magic, crc_off, field_off, val_fn = TARGETS[kind]

with open(path, "r+b") as f:
    sb = f.read(512)
    if sb[:4] != b"XFSB":
        raise SystemExit("targeted mutator: missing XFSB superblock")
    blocksize = struct.unpack_from(">I", sb, 0x04)[0]
    agblocks = struct.unpack_from(">I", sb, 0x54)[0]
    agcount = struct.unpack_from(">I", sb, 0x58)[0]
    sectsize = struct.unpack_from(">H", sb, 0x66)[0]
    if agcount < 1 or sectsize < 512:
        raise SystemExit(f"targeted mutator: unexpected geometry agcount={agcount} sectsize={sectsize}")

    mutated = 0
    for agno in range(agcount):
        off = agno * agblocks * blocksize + sec_idx * sectsize
        f.seek(off)
        buf = bytearray(f.read(sectsize))
        if len(buf) != sectsize or buf[:4] != magic:
            raise SystemExit(f"targeted mutator: AG {agno} offset {off:#x} lacked {magic!r}")
        if struct.unpack_from("<I", buf, crc_off)[0] != xfs_crc32c(buf, crc_off):
            raise SystemExit(f"targeted mutator: AG {agno} {magic!r} had invalid CRC before mutation")
        struct.pack_into(">I", buf, field_off, val_fn(agno, agcount))
        struct.pack_into("<I", buf, crc_off, xfs_crc32c(buf, crc_off))
        f.seek(off)
        f.write(buf)
        mutated += 1
    if mutated != agcount:
        raise SystemExit(f"targeted mutator: mutated {mutated}/{agcount} AGs for {kind}")
PY

        mout="$work/targeted-${kind}.out"
        merr="$work/targeted-${kind}.err"
        if [[ "$mode" == "ro" ]]; then
            disk_arg="$bad:ro"
            guest_arg="--xfs-corrupt"
        else
            disk_arg="$bad"
            guest_arg="--xfs-corrupt-rw"
        fi
        set +e
        timeout 25 "$fused_bin" --mem 256 --cpus 2 --watchdog 15 "${sandbox_flag[@]}" \
            --disk "$disk_arg" -- "$guest_arg" /dev/wda >"$mout" 2>"$merr"
        rc=$?
        set -e
        rm -f "$bad"

        if [[ "$rc" -eq 124 ]]; then
            echo "FAILED: targeted CRC-valid $kind hung past watchdog!" >&2
            cat "$merr" >&2
            tail -40 "$mout" >&2
            exit 1
        fi
        if grep -qE "ERROR: (Address|Thread|UndefinedBehavior)Sanitizer" "$merr"; then
            echo "FAILED: targeted CRC-valid $kind triggered host sanitizer!" >&2
            cat "$merr" >&2
            exit 1
        fi
        if [[ "$rc" -eq 253 ]]; then
            echo "FAILED: targeted CRC-valid $kind panicked guest kernel (rc=253)!" >&2
            cat "$merr" >&2
            tail -40 "$mout" >&2
            exit 1
        fi
        if [[ "$rc" -ne 0 ]]; then
            echo "FAILED: targeted CRC-valid $kind exited rc=$rc (expected clean EFSCORRUPTED rejection)!" >&2
            cat "$merr" >&2
            tail -40 "$mout" >&2
            exit 1
        fi
        # Grep directly on $mout (no tr|grep pipe that could SIGPIPE under pipefail).
        # Require both the expected buffer verifier name (xfs_agi/xfs_agf/xfs_agfl) and an
        # EFSCORRUPTED (EUCLEAN=117) rejection to userspace — or, for RW probes where XFS shuts
        # down the filesystem on metadata corruption, EIO (5) paired with a shutdown diagnostic.
        if ! grep -qE "Metadata corruption detected at .*, ${expected_ops} block " "$mout"; then
            echo "FAILED: targeted CRC-valid $kind did not trigger ${expected_ops} verifier!" >&2
            cat "$merr" >&2
            tail -40 "$mout" >&2
            exit 1
        fi
        euclean_re='^XFS-CORRUPT-REJECTED errno=117[[:space:]]*$|euclean=[1-9]|rw_err=117([[:space:]]|$)'
        if ! grep -qE "$euclean_re" "$mout"; then
            if ! ( [[ "$mode" == "rw" ]] &&
                   grep -qE 'rw_err=5([[:space:]]|$)' "$mout" &&
                   grep -qE 'Filesystem has been shut down|Forcing Shutdown' "$mout" ); then
                echo "FAILED: targeted CRC-valid $kind did not propagate EUCLEAN (or post-shutdown EIO) to userspace!" >&2
                cat "$merr" >&2
                tail -40 "$mout" >&2
                exit 1
            fi
        fi
    done
fi

# ---- Part 4b: Corrupted / hostile XFS image fuzzing (host safety & bounded failure) ----
rejected=0
survived=0
trapped=0
crc_valid=0
for idx in $(seq 1 "$corrupt_cases"); do
    bad="$work/corrupt-$idx.img"
    cp --sparse=auto "$base_img" "$bad"
    python3 - "$bad" "$idx" <<'PY'
import os, random, struct, sys

path = sys.argv[1]
case_id = int(sys.argv[2])
rng = random.Random(0x58465300 + case_id)
size = os.path.getsize(path)

# Castagnoli CRC32C table (XFS v5 stores ~crc32c(~0, buf_with_zero_crc) as little-endian u32).
CRC32C_TABLE = []
for i in range(256):
    c = i
    for _ in range(8):
        c = (c >> 1) ^ 0x82F63B78 if (c & 1) else (c >> 1)
    CRC32C_TABLE.append(c)


def xfs_crc32c(data: bytes, crc_off: int) -> int:
    crc = 0xFFFFFFFF
    end = crc_off + 4
    for idx, b in enumerate(data):
        if crc_off <= idx < end:
            b = 0
        crc = CRC32C_TABLE[(crc ^ b) & 0xFF] ^ (crc >> 8)
    return crc ^ 0xFFFFFFFF


# Known XFS v5 on-disk metadata headers: (magic, size, crc_off, protected_ranges)
# Protected ranges keep magic/UUID/CRC intact so mutations bypass the CRC and UUID verifiers and
# reach deeper XFS structural verifiers, btree walkers, and reflink/inode code.
V5_SECTOR_HEADERS = {
    b"XFSB": (512, 0xE0, [(0, 4), (0x20, 0x30), (0xE0, 0xE4), (0xF8, 0x108)]),
    b"XAGF": (512, 0xD8, [(0, 4), (0x40, 0x50), (0xD8, 0xDC)]),
    b"XAGI": (512, 0x138, [(0, 4), (0x128, 0x138), (0x138, 0x13C)]),
    b"XAFL": (512, 0x20, [(0, 4), (0x08, 0x18), (0x20, 0x24)]),
}
V5_BLOCK_HEADERS = {
    b"AB3B": (4096, 0x34, [(0, 4), (0x20, 0x30), (0x34, 0x38)]),
    b"AB3C": (4096, 0x34, [(0, 4), (0x20, 0x30), (0x34, 0x38)]),
    b"IAB3": (4096, 0x34, [(0, 4), (0x20, 0x30), (0x34, 0x38)]),
    b"FIB3": (4096, 0x34, [(0, 4), (0x20, 0x30), (0x34, 0x38)]),
    b"RMB3": (4096, 0x34, [(0, 4), (0x20, 0x30), (0x34, 0x38)]),
    b"R3FC": (4096, 0x34, [(0, 4), (0x20, 0x30), (0x34, 0x38)]),
    b"BMA3": (4096, 0x40, [(0, 4), (0x28, 0x38), (0x40, 0x44)]),
    b"XDB3": (4096, 0x04, [(0, 4), (0x04, 0x08), (0x18, 0x28)]),
    b"XDD3": (4096, 0x04, [(0, 4), (0x04, 0x08), (0x18, 0x28)]),
    b"XDF3": (4096, 0x04, [(0, 4), (0x04, 0x08), (0x18, 0x28)]),
}

# Target XFS metadata regions (superblock, AGF/AGI/AGFL, root/btree/refcountbt blocks, AG1+,
# and internal log area around mid-image) plus random sparse offsets.
hot_offsets = [
    0, 512, 1024, 1536, 4096, 8192, 12288, 16384, 32768, 65536,
    size // 4, (size // 4) + 512, (size // 4) + 4096,
    size // 2, (size // 2) + 4096, (size // 2) + 65536,
]


def discover_crc_verified(f):
    candidates = []
    # Scan sector-aligned AG headers & v3 inodes across the first 256 KiB of AG0 and AG1.
    scan_bases = [0, size // 4]
    for base in scan_bases:
        limit = min(size, base + 262144)
        for off in range(base, limit, 512):
            f.seek(off)
            head = f.read(8)
            if len(head) < 8:
                break
            magic4 = head[:4]
            if magic4 in V5_SECTOR_HEADERS:
                blen, crc_off, prot = V5_SECTOR_HEADERS[magic4]
                f.seek(off)
                buf = f.read(blen)
                if len(buf) == blen and struct.unpack_from("<I", buf, crc_off)[0] == xfs_crc32c(buf, crc_off):
                    candidates.append((off, blen, crc_off, prot, magic4))
            elif head[:2] == b"IN" and head[4] == 3:
                blen, crc_off = 512, 0x64
                prot = [(0, 5), (0x64, 0x68), (0xA0, 0xB0)]
                f.seek(off)
                buf = f.read(blen)
                if len(buf) == blen and struct.unpack_from("<I", buf, crc_off)[0] == xfs_crc32c(buf, crc_off):
                    candidates.append((off, blen, crc_off, prot, b"INv3"))
            if off % 4096 == 0 and magic4 in V5_BLOCK_HEADERS:
                blen, crc_off, prot = V5_BLOCK_HEADERS[magic4]
                if off + blen <= size:
                    f.seek(off)
                    buf = f.read(blen)
                    if len(buf) == blen and struct.unpack_from("<I", buf, crc_off)[0] == xfs_crc32c(buf, crc_off):
                        candidates.append((off, blen, crc_off, prot, magic4))
    return candidates


def is_protected(pos, width, prot):
    end = pos + width
    return any(not (end <= a or pos >= b) for a, b in prot)


# Leaf record and internal key sizes for XFS v5 btree blocks (`fs/xfs/libxfs/xfs_format.h`).
SHORT_BTREE_LAYOUT = {
    b"AB3B": (8, 8),   # xfs_alloc_rec_t / xfs_alloc_key_t
    b"AB3C": (8, 8),
    b"IAB3": (16, 4),  # xfs_inobt_rec_t / xfs_inobt_key_t
    b"FIB3": (16, 4),
    b"RMB3": (24, 20), # xfs_rmap_rec_t / xfs_rmap_key_t
    b"R3FC": (12, 4),  # xfs_refcount_rec_t / xfs_refcount_key_t
}


def live_ranges_for(kind, buf):
    """Returns byte ranges containing only active XFS v5 structural fields (never spare/slack)."""
    blen = len(buf)
    if kind == b"XFSB":
        # Active superblock fields (excluding sb_uuid/sb_meta_uuid/sb_crc and trailing pad).
        return [(0x04, min(blen, 0xE0)), (0xE4, min(blen, 0xF8))]
    if kind == b"XAGF":
        # Active AGF fields only: core counters/roots/levels (0x04..0x40), rmap/refcount fields
        # (0x50..0x60), and agf_lsn (0xD0..0xD8). Excludes agf_spare64 (0x60..0xD0) and agf_spare2.
        return [(0x04, 0x40), (0x50, 0x60), (0xD0, 0xD8)]
    if kind == b"XAGI":
        # Active AGI header fields (0x04..0x28) and agi_lsn/free_root/free_level (0x140..0x150),
        # excluding agi_pad32 (0x13C..0x140) and empty unlinked hash buckets.
        return [(0x04, 0x28), (0x140, min(blen, 0x150))]
    if kind == b"XAFL":
        # Active AGFL header (seqno, lsn) plus only populated (non-NULLAGBLOCK) freelist slots.
        ranges = [(0x04, 0x08), (0x18, 0x20)]
        for pos in range(0x24, min(blen, 0x64), 4):
            if struct.unpack_from(">I", buf, pos)[0] != 0xFFFFFFFF:
                ranges.append((pos, pos + 4))
        return ranges
    if kind == b"INv3":
        # Active v3 inode core fields (0x08..0x94), excluding di_pad2 (0x94..0xA0) and empty fork.
        return [(0x08, 0x94)]
    if kind in SHORT_BTREE_LAYOUT:
        level, numrecs = struct.unpack_from(">HH", buf, 0x04)
        rec_size, key_size = SHORT_BTREE_LAYOUT[kind]
        ranges = [(0x04, 0x34)]
        if numrecs > 0:
            elem = rec_size if level == 0 else key_size
            active_end = min(blen, 0x38 + numrecs * elem)
            if active_end > 0x38:
                ranges.append((0x38, active_end))
        return ranges
    if kind == b"BMA3":
        level, numrecs = struct.unpack_from(">HH", buf, 0x04)
        ranges = [(0x04, 0x40)]
        if numrecs > 0:
            elem = 16 if level == 0 else 8
            active_end = min(blen, 0x48 + numrecs * elem)
            if active_end > 0x48:
                ranges.append((0x48, active_end))
        return ranges
    if kind in (b"XDB3", b"XDD3", b"XDF3"):
        # Active dir3/free header fields (blkno, lsn, owner, bestfree/free header).
        return [(0x08, 0x40)]
    return [(0x04, min(blen, 0x40))]


with open(path, "r+b") as f:
    if case_id % 2 == 1:
        # CRC-valid structural corruption: mutate live fields inside a CRC-verified XFS v5 metadata
        # object and recompute its CRC32C so the corruption bypasses the CRC verifier.
        candidates = discover_crc_verified(f)
        if not candidates:
            raise SystemExit("CRC-valid XFS mutator found 0 CRC-verified v5 metadata blocks")
        # Group by kind so every run exercises superblocks, AGF/AGI, inodes, and btrees.
        by_kind = {}
        for item in candidates:
            by_kind.setdefault(item[4], []).append(item)
        kinds = sorted(by_kind.keys())
        chosen_kind = kinds[(case_id // 2) % len(kinds)]
        off, blen, crc_off, prot, _ = rng.choice(by_kind[chosen_kind])
        f.seek(off)
        orig = f.read(blen)
        buf = bytearray(orig)
        # Collect every 4-byte-aligned live structural word not covered by magic/UUID/CRC.
        positions = []
        for lo, hi in live_ranges_for(chosen_kind, buf):
            start = (lo + 3) & ~3
            for pos in range(start, hi - 3, 4):
                if not is_protected(pos, 4, prot):
                    positions.append(pos)
        if not positions:
            raise SystemExit(f"no live unprotected fields found in {chosen_kind!r}")
        # Mutate 1..4 distinct live structural words, guaranteeing an actual byte change each time.
        extremes = [0, 1, 2, 0xFFFF, 0x7FFFFFFF, 0xFFFFFFFF]
        mutated = 0
        for pos in rng.sample(positions, min(len(positions), rng.randint(1, 4))):
            before = bytes(buf[pos:pos + 4])
            if rng.random() < 0.6:
                struct.pack_into(">I", buf, pos, rng.choice(extremes))
            if bytes(buf[pos:pos + 4]) == before:
                buf[pos + rng.randrange(4)] ^= 1 << rng.randrange(8)
            mutated += 1
        if mutated == 0 or bytes(buf) == orig:
            raise SystemExit(f"failed to mutate any live unprotected field in {chosen_kind!r}")
        new_crc = xfs_crc32c(buf, crc_off)
        struct.pack_into("<I", buf, crc_off, new_crc)
        f.seek(off)
        f.write(buf)
    else:
        mode = (case_id // 2) % 4
        if mode == 0:
            # Bit-flips inside metadata header / btree blocks.
            off = hot_offsets[case_id % len(hot_offsets)]
            f.seek(off)
            b = bytearray(f.read(4096))
            for _ in range(rng.randint(1, 24)):
                pos = rng.randrange(len(b))
                b[pos] ^= 1 << rng.randrange(8)
            f.seek(off)
            f.write(b)
        elif mode == 1:
            # Overwrite a metadata block with extreme values (0xff / 0x00 / random).
            off = hot_offsets[(case_id * 3) % len(hot_offsets)]
            fill = bytes([0xff] * 4096) if (case_id & 4) else os.urandom(4096)
            f.seek(off)
            f.write(fill)
        elif mode == 2:
            # Spray small corruptions across multiple AGs and btree/log regions.
            for _ in range(16):
                off = rng.choice(hot_offsets) + rng.randrange(0, 4096)
                if off < size:
                    f.seek(off)
                    f.write(bytes([rng.randrange(256) for _ in range(rng.randint(1, 64))]))
        else:
            # Zero a 4 KiB metadata block (e.g. root inode / btree / AGF / log header).
            off = hot_offsets[(case_id * 5) % len(hot_offsets)]
            f.seek(off)
            f.write(b"\x00" * 4096)
PY
    if (( idx % 2 == 1 )); then
        crc_valid=$((crc_valid + 1))
    fi

    mout="$work/corrupt-$idx.out"
    merr="$work/corrupt-$idx.err"
    set +e
    timeout 25 "$fused_bin" --mem 256 --cpus 2 --watchdog 15 "${sandbox_flag[@]}" \
        --disk "$bad:ro" -- --xfs-corrupt /dev/wda >"$mout" 2>"$merr"
    rc=$?
    set -e
    rm -f "$bad"

    # Host safety invariants:
    # - Never timeout (rc == 124).
    # - Never die from a host fatal signal (128+SIGSEGV/SIGABRT/SIGBUS/SIGILL/SIGFPE) or sanitizer.
    if [[ "$rc" -eq 124 ]]; then
        echo "FAILED: corrupt XFS case=$idx hung past watchdog!" >&2
        cat "$merr" >&2
        tail -40 "$mout" >&2
        exit 1
    fi
    if grep -qE "ERROR: (Address|Thread|UndefinedBehavior)Sanitizer" "$merr"; then
        echo "FAILED: corrupt XFS case=$idx triggered host sanitizer!" >&2
        cat "$merr" >&2
        exit 1
    fi
    if [[ "$rc" -eq 253 ]]; then
        echo "FAILED: corrupt XFS case=$idx panicked guest kernel (rc=253)!" >&2
        cat "$merr" >&2
        tail -40 "$mout" >&2
        exit 1
    fi
    if [[ "$rc" -gt 128 && "$rc" -ne 254 ]]; then
        echo "FAILED: corrupt XFS case=$idx killed host with signal $((rc - 128)) (rc=$rc)!" >&2
        cat "$merr" >&2
        tail -40 "$mout" >&2
        exit 1
    fi
    if [[ "$rc" -eq 254 ]]; then
        trapped=$((trapped + 1))
    elif tr -d '\r' <"$mout" | grep -q "^XFS-CORRUPT-REJECTED "; then
        rejected=$((rejected + 1))
    elif tr -d '\r' <"$mout" | grep -q "^XFS-CORRUPT-SURVIVED "; then
        survived=$((survived + 1))
    fi
done

echo "FUSED-XFS-FUZZ-OK (hostile_ops=$hostile_ops, seeds=[$fuzz_seeds], crash_rounds=$crash_rounds, corrupt=$corrupt_cases [crc_valid=$crc_valid rejected=$rejected survived=$survived trapped=$trapped])"
