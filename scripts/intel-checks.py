#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Runs this checkout's CPU-dependent checks (scripts/test-cpu.sh) on an Intel machine, as production
has and no usual test host or CI runner does: rents a hotbed cloud node on AWS, runs the parts on it
side by side, each in a session and workspace of its own, brings their logs back, and deletes the
node, whatever happened.

    intel-checks.py                      rent a node, run every part, delete the node
    intel-checks.py guest:3/4            one part of them (test-cpu.sh's names)
    intel-checks.py --node HOST          on a node already there, which is left as it is
    intel-checks.py --node HOST --vendor amd    a rehearsal, free, on an AMD node

It costs money: `hotbed cloud offers --provider aws` has the prices, and the node's is printed as it
is ordered. If this is killed outright, hotbed deletes the node once it has been idle for IDLE, and
after --max-lifetime whatever runs on it.

Exits 0 if every part passed, 1 if one failed, 2 if the node couldn't be had. The logs are in
--output: PART.log, as the run printed it, and PART/logs.tar.gz, the guest cases' own.
"""

import argparse
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# The guest suite in shares, as it is most of the time: side by side, each in a VM of its own.
PARTS = ("unit", "firecracker", "guest:1/4", "guest:2/4", "guest:3/4", "guest:4/4")
PLAN = "r8id.4xlarge"
REGION = "us-east-2"
IDLE = "30m"
RESULTS = "/var/tmp/cladefs-cpu"
# How long a node may take from its order to its first run; and how often to ask.
READY_SECS = 30 * 60
POLL_SECS = float(os.environ.get("INTEL_CHECKS_POLL_SECS", 10))
# How long its deletion may take (45 s or so, measured).
GONE_SECS = float(os.environ.get("INTEL_CHECKS_GONE_SECS", 300))

COMING_UP = ("CLOUD_NODE_STATE_CREATING", "CLOUD_NODE_STATE_BOOTING")


class NoNode(Exception):
    """No Intel node to run on."""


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
        raise NoNode("\n  ".join(filter(None, (f"hotbed {' '.join(args[:2])}: {why}", error.get("suggestion")))))
    return answer["data"]


def cloud_node(host):
    """The cloud node named `host`, as `hotbed cloud ls` has it, or None."""
    return next((node for node in hotbed("cloud", "ls").get("nodes", []) if node["hostname"] == host), None)


@contextmanager
def uninterrupted():
    """Holds an interrupt back until the block ends."""
    held = signal.pthread_sigmask(signal.SIG_BLOCK, (signal.SIGINT, signal.SIGTERM, signal.SIGHUP))
    try:
        yield
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, held)


def rent(args):
    """Orders a node, as `hotbed cloud create` answers."""
    try:
        made = hotbed("cloud", "create", "--provider", "aws", "--plan", args.plan, "--region", args.region,
                      "--max-lifetime", args.max_lifetime, "--idle-destroy-after", IDLE)
        return made.get("node", made)
    except NoNode as error:
        # Said here: an interrupt held back until now ends this in place of the exception.
        print(f"intel-checks: {error}\n  See `hotbed cloud ls` before ordering again: AWS may have made it.",
              file=sys.stderr, flush=True)
        raise NoNode("no node was had") from error


def wait_ready(host):
    deadline = time.monotonic() + READY_SECS
    while True:
        node = cloud_node(host)
        state = node["state"] if node else "gone"
        if state == "CLOUD_NODE_STATE_READY":
            return
        if state not in COMING_UP or time.monotonic() > deadline:
            raise NoNode(f"{host} is {state} {(node or {}).get('detail', '')}".rstrip())
        time.sleep(POLL_SECS)


def delete(host):
    """Deletes the node, and waits to see it gone: asked, hotbed answers before AWS has done it, and
    goes on asking if AWS refuses."""
    why = "it is still there"
    try:
        with uninterrupted():
            hotbed("cloud", "destroy", host, "--force")
    except NoNode as error:
        why = str(error)
    deadline = time.monotonic() + GONE_SECS
    while True:
        try:
            node = cloud_node(host)
            if node is None or node["state"] == "CLOUD_NODE_STATE_DESTROYED":
                print(f"deleted {host}", flush=True)
                return
            why = node.get("detail") or why
        except NoNode as error:
            why = str(error)
        if time.monotonic() > deadline:
            raise NoNode(f"{host} may still be running, at a cost: hotbed cloud destroy {host} ({why})")
        time.sleep(POLL_SECS)


def run_part(host, vendor, part, output):
    """Runs `part` on `host` in a session of its own, which it ends; whether it passed."""
    name = part.replace(":", "-").replace("/", "-")
    session = hotbed("session", "start", "-p", "cladefs", "--omit-memories", "--omit-skills")["id"]
    try:
        with open(output / f"{name}.log", "w") as log:
            status = subprocess.run(
                ["hotbed", "run", "--node", host, "--kvm", "--wait", "0", "--soft-limit", "0", "--mem", "8G",
                 "--keep-idle", "--kind", "test", "--env", f"CLADEFS_CPU_RESULTS={RESULTS}",
                 "-d", f"cladefs's CPU-dependent checks on {vendor}: {part}",
                 "--", "scripts/test-cpu.sh", vendor, part],
                cwd=ROOT, env={**os.environ, "HOTBED_SESSION": session}, stdout=log,
                stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL).returncode
        try:
            hotbed("workspace", "download", f"{RESULTS}/logs.tar.gz", "-o", str(output / name), session=session)
        except NoNode as error:
            print(f"{part}: its cases' logs didn't come back: {error}", flush=True)
    finally:
        hotbed("session", "end", session=session)
    print(f"{part}: {'passed' if status == 0 else f'failed ({status})'}: {output / name}.log", flush=True)
    return status == 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("parts", nargs="*", metavar="PART", help=f"default: {' '.join(PARTS)}")
    parser.add_argument("--node", help="run on this node, neither rented nor deleted")
    parser.add_argument("--vendor", choices=("intel", "amd"), default="intel", help="the CPU's, of --node's")
    parser.add_argument("--plan", default=PLAN)
    parser.add_argument("--region", default=REGION)
    parser.add_argument("--max-lifetime", default="3h")
    parser.add_argument("--output", type=Path, help="where the logs go (default: a new directory)")
    args = parser.parse_args(argv)
    if args.vendor != "intel" and not args.node:
        parser.error("--vendor goes with --node: the nodes rented are Intel's")
    output = (args.output or Path(tempfile.mkdtemp(prefix="intel-checks."))).resolve()
    output.mkdir(parents=True, exist_ok=True)
    # Terminated, it still deletes the node, as it does interrupted.
    for ending in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(ending, lambda number, _: sys.exit(128 + number))
    host = args.node
    try:
        # The node goes before the pool waits for its runs: interrupted, they end with it.
        with ThreadPoolExecutor(len(args.parts or PARTS)) as pool:
            try:
                if not args.node:
                    with uninterrupted():
                        node = rent(args)
                        host = node["hostname"]
                    print(f"ordered {host} ({args.plan}, ${node.get('hourlyUsd', 0):.2f}/h, deleted in "
                          f"{args.max_lifetime} at the latest)", flush=True)
                    wait_ready(host)
                passed = list(pool.map(lambda part: run_part(host, args.vendor, part, output), args.parts or PARTS))
            finally:
                if host and not args.node:
                    delete(host)
    except NoNode as error:
        print(f"intel-checks: {error}", file=sys.stderr)
        return 2
    return 0 if all(passed) else 1


if __name__ == "__main__":
    sys.exit(main())
