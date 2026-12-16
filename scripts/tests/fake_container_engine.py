# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""A container engine, docker's commands as scripts/lib/containers.sh calls them, for its tests
(test_containers.py): each call's words appended to $FAKE_ENGINE/calls, a line each, and `run -d`
printing the container's ID, `container-1`. `events` prints the lines of $FAKE_ENGINE/events, the
container's health events as docker formats their Action, but for a line `sleep SECONDS`, which it
waits for, then stays, as docker's stream does, until it is killed. It notes in $FAKE_ENGINE/times
when it was about to write each event and when it was killed (`wrote T`, `killed T`, on the
system's monotonic clock), so that a test measures its caller's wait from within the one process. `logs` prints "the server's log"; `stop` and `info` print nothing. A command
this doesn't know fails, so that its test does too.

Usage: python3 fake_container_engine.py ARG...
"""

import os
import signal
import sys
import time
from pathlib import Path

STATE = Path(os.environ["FAKE_ENGINE"])


def note(what):
    with open(STATE / "times", "a") as times:
        print(what, time.monotonic(), file=times)


def killed(_signal, _frame):
    note("killed")
    os._exit(0)


def main(args):
    with open(STATE / "calls", "a") as calls:
        print(" ".join(args), file=calls)
    command = args[0]
    if command == "run":
        print("container-1")
    elif command == "events":
        signal.signal(signal.SIGTERM, killed)
        events = STATE / "events"
        for line in events.read_text().splitlines() if events.exists() else []:
            if line.startswith("sleep "):
                time.sleep(float(line.removeprefix("sleep ")))
            else:
                # Noted first: its caller's wait for the next starts only once this is written.
                note("wrote")
                print(line, flush=True)
        signal.pause()
    elif command == "logs":
        print("the server's log")
    elif command in ("stop", "info"):
        pass
    else:
        sys.exit(f"fake engine: unknown command {args}")


if __name__ == "__main__":
    main(sys.argv[1:])
