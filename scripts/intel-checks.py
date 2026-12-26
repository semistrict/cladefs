#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Runs this checkout's CPU-dependent checks (scripts/test-cpu.sh) on an Intel machine, as production
has and no usual test host or CI runner does: builds them on one of hotbed's usual nodes, keeps a
snapshot of that workspace, rents a hotbed cloud node on AWS, runs the parts on it side by side, each
in a session of its own and a workspace forked from the snapshot, brings their logs back, and deletes
the node and the snapshot, whatever happened.

    intel-checks.py                      rent a node, run every part, delete the node
    intel-checks.py guest:3/4            one part of them (test-cpu.sh's names)
    intel-checks.py --node HOST          on a node already there, which is left as it is
    intel-checks.py --node HOST --vendor amd    a rehearsal, free, on an AMD node

It costs money: `hotbed cloud offers --provider aws` has the prices, and the node's is printed as it
is ordered. If this is killed outright, hotbed deletes the node once it has been idle for IDLE, and
after --max-minutes whatever runs on it; a part not done LOGS_SECS before then is ended, and fails.

Exits 0 if every part passed, 1 if one failed, 2 if they couldn't be built or the node couldn't be
had. The logs are in --output: build.log and PART.log, as each run printed it, and PART/logs.tar.gz,
the guest cases' own.
"""

import argparse
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor, wait
from contextlib import contextmanager, nullcontext
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# The guest suite in shares, as it is most of the time: side by side, each in a VM of its own.
PARTS = ("unit", "firecracker", "guest:1/4", "guest:2/4", "guest:3/4", "guest:4/4")
# The memory each run reserves of its node: its peak, and some room. It doesn't set how many jobs Bazel
# gets: .hotbed/build-resources.sh goes by the VM's memory, which hotbed makes 32 GiB for any
# reservation up to that, on a node with as much. The build peaks at 12 GiB, from nothing or from a
# base. From nothing, side by side, its 13 jobs took 3859 s and the 16 a reservation of 40G gave it
# 4097 s, one run each; from a base the times were too noisy to tell apart
# (profiles/runs/2026-12-26-cpu-checks-build-*.json).
BUILD_MEM = "16G"
# Of the parts, a share of the guest suite reaches 13 GiB with its VMs; the others stay under 4.
MEM = {"unit": "8G", "firecracker": "8G"}
GUESTS_MEM = "14G"
PLAN = "r8id.4xlarge"
REGION = "us-east-2"
IDLE = "30m"
RESULTS = "/var/tmp/cladefs-cpu"
# How long a node may take from its order to its first run; and how often to ask.
READY_SECS = 30 * 60
POLL_SECS = float(os.environ.get("INTEL_CHECKS_POLL_SECS", 10))
# Of a rented node's time, what is left for the logs to come back.
LOGS_SECS = 10 * 60
# How long its deletion may take (45 s or so, measured).
GONE_SECS = float(os.environ.get("INTEL_CHECKS_GONE_SECS", 300))

ENDINGS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
COMING_UP = ("CLOUD_NODE_STATE_CREATING", "CLOUD_NODE_STATE_BOOTING")


class NotRun(Exception):
    """The parts couldn't be run: they don't build, or there is no node to run them on."""


def hotbed(*args, session=None):
    """What `hotbed ARGS --json` answers, its `data`. Outside the checkout and this thread, whose
    session it would otherwise answer with in place of a new one. A terminal's Ctrl-C doesn't reach it:
    it ends at one, whatever it inherits, and an order cut short may still be made."""
    env = {name: value for name, value in os.environ.items()
           if name not in ("T3CODE_THREAD_ID", "HOTBED_SESSION")}
    if session:
        env["HOTBED_SESSION"] = session
    ran = subprocess.run(["hotbed", *args, "--json"], cwd=tempfile.gettempdir(), env=env,
                         capture_output=True, text=True, start_new_session=True)
    try:
        answer = json.loads(ran.stdout)
    except ValueError:
        answer = {}
    if ran.returncode or not answer.get("ok"):
        error = answer.get("error", {})
        why = error.get("message") or ran.stderr.strip() or ran.stdout.strip()
        # What to do about it: of an order AWS never confirmed, the only place its node is named.
        raise NotRun("\n  ".join(filter(None, (f"hotbed {' '.join(args[:2])}: {why}", error.get("suggestion")))))
    return answer["data"]


def cloud_node(host):
    """The cloud node named `host`, as `hotbed cloud ls` has it, or None."""
    return next((node for node in hotbed("cloud", "ls").get("nodes", []) if node["hostname"] == host), None)


@contextmanager
def interruptible():
    """Lets this be interrupted while the block waits. Everywhere else a signal is held until the next
    such block (main), or for good: nothing is made or deleted in part, nor its name lost."""
    signal.pthread_sigmask(signal.SIG_UNBLOCK, ENDINGS)
    try:
        yield
    finally:
        signal.pthread_sigmask(signal.SIG_BLOCK, ENDINGS)


@contextmanager
def held(made, unmake):
    """`made`, unmade with the block, however it ends."""
    try:
        yield made
    finally:
        unmake(made)


def rent(args):
    """Orders a node, as `hotbed cloud create` answers. Says nothing of it: until it is held, a print
    that fails (a closed pipe) would lose it."""
    try:
        made = hotbed("cloud", "create", "--provider", "aws", "--plan", args.plan, "--region", args.region,
                      "--max-lifetime", f"{args.max_minutes}m", "--idle-destroy-after", IDLE)
        return made.get("node", made)
    except NotRun as error:
        raise NotRun("no node was had: see `hotbed cloud ls` before ordering again, as AWS may have made it") from error


def wait_ready(host):
    deadline = time.monotonic() + READY_SECS
    while True:
        with interruptible():
            node = cloud_node(host)
        state = node["state"] if node else "gone"
        if state == "CLOUD_NODE_STATE_READY":
            return
        if state not in COMING_UP or time.monotonic() > deadline:
            raise NotRun(f"{host} is {state} {(node or {}).get('detail', '')}".rstrip())
        with interruptible():
            time.sleep(POLL_SECS)


def delete(host):
    """Deletes the node, and waits to see it gone: asked, hotbed answers before AWS has done it, and
    goes on asking if AWS refuses."""
    why = "it is still there"
    try:
        hotbed("cloud", "destroy", host, "--force")
    except NotRun as error:
        why = str(error)
    deadline = time.monotonic() + GONE_SECS
    while True:
        try:
            node = cloud_node(host)
            if node is None or node["state"] == "CLOUD_NODE_STATE_DESTROYED":
                print(f"deleted {host}", flush=True)
                return
            why = node.get("detail") or why
        except NotRun as error:
            why = str(error)
        if time.monotonic() > deadline:
            raise NotRun(f"{host} may still be running, at a cost: hotbed cloud destroy {host} ({why})")
        time.sleep(POLL_SECS)


def session():
    """A hotbed session of this run's, ended with the block, and its workspaces with it."""
    return held(hotbed("session", "start", "-p", "cladefs", "--omit-memories", "--omit-skills")["id"],
                lambda name: hotbed("session", "end", session=name))


def run(session, log, what, options, *command, clients=None):
    """Runs `command` in a workspace of `session`'s, printing to the file `log`; its status. Its client
    joins `clients`, whose end is the run's, as far as this waits for it (stopping)."""
    with open(log, "w") as out:
        client = subprocess.Popen(
            ["hotbed", "run", "--wait", "0", "--soft-limit", "0", *options,
             "--env", f"CLADEFS_CPU_RESULTS={RESULTS}", "-d", f"cladefs's CPU-dependent checks: {what}",
             "--", *command],
            cwd=ROOT, env={**os.environ, "HOTBED_SESSION": session}, stdout=out,
            stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL)
    if clients is not None:
        clients.append(client)
    try:
        return client.wait()
    except BaseException:
        client.kill()
        client.wait()
        raise


def build(parts, output):
    """A snapshot of a workspace where `parts` are built: once, for all of them, on a usual node."""
    log = output / "build.log"
    kinds = dict.fromkeys(part.partition(":")[0] for part in parts)
    with session() as building:
        with interruptible():
            status = run(building, log, "build", ["--arch", "amd64", "--mem", BUILD_MEM, "--kind", "build"],
                         "scripts/test-cpu.sh", "build", *kinds)
        if status:
            raise NotRun(f"they don't build: {log}")
        print(f"built: {log}", flush=True)
        return hotbed("workspace", "snapshot", "--name", "intel-checks", "--release", session=building)["id"]


@contextmanager
def stopping(running, clients):
    """Ends the parts `running` with the block if it fails or is interrupted, as nothing else does on a
    node that stays: kills their `clients`, a late one too, upon which each ends its session."""
    try:
        yield
    except BaseException:
        while wait(running, timeout=0.1).not_done:
            for client in tuple(clients):
                client.kill()
        raise


def run_part(host, vendor, part, snapshot, until, output, clients):
    """Runs `part` on `host`, `until` a time since the epoch at most; whether it passed."""
    name = part.replace(":", "-").replace("/", "-")
    with session() as running:
        # No limit of hotbed's, two hours unless told: at `until` the part ends itself, and keeps its logs.
        status = run(running, output / f"{name}.log", f"{part} on {vendor}",
                     ["--node", host, "--kvm", "--from-snapshot", snapshot, "--no-sync", "--hard-limit", "0",
                      "--mem", MEM.get(part, GUESTS_MEM), "--keep-idle", "--kind", "test",
                      "--env", "CLADEFS_CPU_PREBUILT=1", "--env", f"CLADEFS_CPU_UNTIL={int(until)}"],
                     "scripts/test-cpu.sh", vendor, part, clients=clients)
        try:
            hotbed("workspace", "download", f"{RESULTS}/logs.tar.gz", "-o", str(output / name), session=running)
        except NotRun as error:
            print(f"{part}: its cases' logs didn't come back: {error}", flush=True)
    print(f"{part}: {'passed' if status == 0 else f'failed ({status})'}: {output / name}.log", flush=True)
    return status == 0


def run_parts(args, parts, output):
    """Builds and runs `parts`; whether every one passed."""
    with held(build(parts, output), lambda snapshot: hotbed("workspace", "snapshot-rm", snapshot)) as snapshot, \
            ThreadPoolExecutor(len(parts)) as pool, stopping(running := [], clients := []):
        with interruptible():
            pass  # Before it costs anything.
        until = time.time() + args.max_minutes * 60 - LOGS_SECS
        # The node goes before the parts are waited for.
        with nullcontext({"hostname": args.node}) if args.node else \
                held(rent(args), lambda node: delete(node["hostname"])) as node:
            host = node["hostname"]
            if not args.node:
                print(f"ordered {host} ({args.plan}, ${node.get('hourlyUsd', 0):.2f}/h, deleted in "
                      f"{args.max_minutes} minutes at the latest)", flush=True)
                wait_ready(host)
            # Started with signals held, as a thread that takes one hands it to this one.
            running += [pool.submit(run_part, host, args.vendor, part, snapshot, until, output, clients)
                        for part in parts]
            with interruptible():
                wait(running)
            return all([part.result() for part in running])


def reasons(error):
    """What each NotRun of `error`'s said, the first first: a cleanup that fails hides no other."""
    said = reasons(error.__context__) if error.__context__ else []
    return [*said, str(error)] if isinstance(error, NotRun) else said


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("parts", nargs="*", metavar="PART", help=f"default: {' '.join(PARTS)}")
    parser.add_argument("--node", help="run on this node, neither rented nor deleted")
    parser.add_argument("--vendor", choices=("intel", "amd"), default="intel", help="the CPU's, of --node's")
    parser.add_argument("--plan", default=PLAN)
    parser.add_argument("--region", default=REGION)
    parser.add_argument("--max-minutes", type=int, default=180,
                        help="how long the node may live, or the runs on --node's take")
    parser.add_argument("--output", type=Path, help="where the logs go (default: a new directory)")
    args = parser.parse_args(argv)
    if args.vendor != "intel" and not args.node:
        parser.error("--vendor goes with --node: the nodes rented are Intel's")
    output = (args.output or Path(tempfile.mkdtemp(prefix="intel-checks."))).resolve()
    output.mkdir(parents=True, exist_ok=True)
    # Terminated, it still deletes the node, as it does interrupted: see interruptible.
    signal.pthread_sigmask(signal.SIG_BLOCK, ENDINGS)
    for ending in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(ending, lambda number, _: sys.exit(128 + number))
    try:
        return 0 if run_parts(args, args.parts or PARTS, output) else 1
    except NotRun as error:
        for reason in reasons(error):
            print(f"intel-checks: {reason}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
