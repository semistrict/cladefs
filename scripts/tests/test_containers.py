# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests of scripts/lib/containers.sh's healthy_container (TASK-239): a container is ready when
its engine says its health check passed, which it waits for, and not before; one that never says so
fails in time, its log said and the container stopped. And the scripts that start servers so wait,
probing nothing from outside: a probe of RustFS retrying all errors into /dev/null exited 23 on
Linux (CI run 42423429301), as curl couldn't truncate what it had written."""

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from script import SCRIPTS

FAKE = Path(__file__).resolve().parent / "fake_container_engine.py"
# healthy_container's HEALTHY_WITHIN when unset: a test that waits half of it waited for the default
# or past a healthy event, whatever the host's load.
DEFAULT_WITHIN = 120


class HealthyContainer(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.state = Path(self.dir.name)
        engine = self.state / "docker"
        engine.write_text(f"#!/bin/sh\nexec {sys.executable} {FAKE} \"$@\"\n")
        engine.chmod(0o755)
        self.engine = engine

    def tearDown(self):
        self.dir.cleanup()

    def start(self, events, within=DEFAULT_WITHIN):
        """healthy_container's status, output and error, the engine's health events `events`."""
        (self.state / "events").write_text("".join(f"{event}\n" for event in events))
        script = (
            f'source "{SCRIPTS}/lib/containers.sh"; '
            f'healthy_container "{self.engine}" "curl -fsS http://127.0.0.1:9000/health/ready" '
            f"-p 127.0.0.1:1234:9000 the-image serve"
        )
        env = dict(os.environ, FAKE_ENGINE=str(self.state), HEALTHY_WITHIN=str(within))
        try:
            done = subprocess.run(["bash", "-c", script], capture_output=True, text=True, env=env,
                                  timeout=DEFAULT_WITHIN / 2)
        except subprocess.TimeoutExpired:
            self.fail(f"healthy_container waited past {DEFAULT_WITHIN / 2} s, its HEALTHY_WITHIN "
                      f"{within} s or the healthy event not ending its wait")
        return done.returncode, done.stdout, done.stderr

    def calls(self):
        return (self.state / "calls").read_text().splitlines()

    def waited(self):
        """How long healthy_container waited on the engine's events after the last it wrote, until it
        killed their stream: measured in the stream's own process, no start-up in it. None if the
        stream wrote no event before it was killed: started too late, its caller had given up."""
        times = self.state / "times"
        wrote = killed = None
        for what, at in map(str.split, times.read_text().splitlines() if times.exists() else []):
            if what == "wrote":
                wrote = float(at)
            elif what == "killed":
                killed = float(at)
        if wrote is None:
            return None
        self.assertIsNotNone(killed, "it left the engine's event stream running")
        return killed - wrote

    def test_a_container_is_ready_once_its_engine_says_it_is_healthy(self):
        status = self.start(["health_status: starting", "health_status: unhealthy",
                             "health_status: healthy"])
        self.assertEqual(status, (0, "container-1\n", ""))
        run, events = self.calls()
        # It ended its wait at the healthy event: from the event's writing to the stream's end is
        # bash reading a line and killing a process, no start-up in it, not waiting.
        self.assertLess(self.waited(), 5, "it waited on past the healthy event")
        self.assertEqual(run, "run -d --rm --health-cmd curl -fsS http://127.0.0.1:9000/health/ready "
                              "--health-interval 1s --health-retries 120 -p 127.0.0.1:1234:9000 "
                              "the-image serve")
        self.assertRegex(events, r"^events --since \d+ --filter container=container-1 "
                                 r"--filter event=health_status --format \{\{\.Action\}\}$")

    def test_a_container_never_healthy_fails_in_time_stopped(self):
        # Healthy only well past HEALTHY_WITHIN: a helper waiting longer than it was told says healthy.
        # A host so slow that the engine's event stream starts after HEALTHY_WITHIN leaves nothing to
        # measure (the helper rightly gave up first): that run is tried again, a few times at most.
        for _ in range(3):
            for name in ("calls", "times"):
                (self.state / name).unlink(missing_ok=True)
            status = self.start(["health_status: starting", "health_status: unhealthy", "sleep 5",
                                 "health_status: healthy"], within=1)
            self.assertEqual(status, (1, "", "container container-1 didn't say it was healthy "
                                             "within 1 s:\nthe server's log\n"))
            self.assertEqual(self.calls()[-2:], ["logs container-1", "stop container-1"])
            waited = self.waited()
            if waited is not None:
                break
        else:
            self.fail("the engine's event stream started after HEALTHY_WITHIN in each of 3 runs")
        # It waited out HEALTHY_WITHIN after the last event, not less: the engine's start-ups around
        # its wait are the host's load, which no bound here measures.
        self.assertGreaterEqual(waited, 1, "it gave up before HEALTHY_WITHIN")

    def test_the_servers_scripts_wait_for_their_health_and_probe_nothing(self):
        text = (SCRIPTS / "test-azurite.sh").read_text()
        self.assertIn("healthy_container \"$engine\" 'nc -z 127.0.0.1 10000'", text)
        self.assertNotIn("--retry", text)
        # RustFS is a process of its release's binary, not a container, whose readiness it asks
        # directly, each probe once (TASK-330.5).
        text = (SCRIPTS / "lib" / "rustfs.sh").read_text()
        self.assertNotIn("container_engine", text)
        self.assertIn('curl -fsS -o /dev/null --max-time 2 "$AWS_ENDPOINT/health/ready"', text)
        # The scripts that keep what they test in RustFS's bucket start it so, through the lib.
        for name in ["test-rustfs.sh", "test-e2e-rustfs.sh"]:
            text = (SCRIPTS / name).read_text()
            self.assertIn('source "$root/scripts/lib/rustfs.sh"', text, name)
            self.assertNotIn("healthy_container", text, name)


if __name__ == "__main__":
    unittest.main()
