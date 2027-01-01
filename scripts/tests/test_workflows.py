# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""What CI runs changes by a commit alone (board 8603): every action a workflow or a composite
action of .github uses is pinned by its full commit, its release named beside it, as a tag or
branch can move under it and run with the workflows' caches and artifacts; every workflow's token
reads the repository and nothing more unless a job says why; and Rust is the version
rust-toolchain.toml pins, CI's and the test hosts' alike, with nightly versions pinned by date:
`dtolnay/rust-toolchain@stable` had new rustc and clippy releases change CI under it (board 2292,
TASK-274).

And a job of ci.yml depends on its run's commit or event only where it must, as hotbed reuses a pass
on the same tree of any job but those."""

import os
import re
import subprocess
import unittest
from pathlib import Path

from script import SCRIPTS

ROOT = SCRIPTS.parent
GITHUB = ROOT / ".github"
# `uses: OWNER/REPO[/PATH]@COMMIT # vX.Y.Z`, or a local action or workflow.
PINNED = re.compile(r"^[\w.-]+/[\w.-]+(/[\w./-]+)?@[0-9a-f]{40} # v\d+(\.\d+){1,2}$")
# A name for the run a job is in, its commit or its event, as hotbed's usesRunContext has it.
RUN_CONTEXT = re.compile(
    r"\bgithub\s*(\[|\.(?!com\b))|\btoJSON\(\s*github\s*\)|\bHOTBED_CI_(RUN|JOB)_ID\b"
    r"|\bGITHUB_(SHA|REF|EVENT|ACTOR|HEAD|BASE|PR|RUN|WORKFLOW|REPOSITORY)(_\w+)?\b", re.IGNORECASE)


def code(path):
    """A file's text without its comment lines."""
    return "".join(line for line in path.read_text().splitlines(keepends=True)
                   if not line.lstrip().startswith("#"))


def uses():
    """Each `uses:` of .github's YAML: (file, value)."""
    for path in sorted(GITHUB.rglob("*.yml")):
        for value in re.findall(r"^\s*(?:- )?uses: (.+)$", path.read_text(), re.MULTILINE):
            yield path.relative_to(ROOT), value.strip()


def channel(path):
    return re.search(r'^channel = "(.+)"$', (ROOT / path).read_text(), re.MULTILINE).group(1)


class Workflows(unittest.TestCase):
    def test_every_action_is_pinned_by_commit(self):
        unpinned = [(str(path), value) for path, value in uses()
                    if not value.startswith("./") and not PINNED.match(value)]
        self.assertEqual(unpinned, [])

    def test_one_commit_per_action(self):
        """An action's steps all run one release of it: actions/cache's restore and save too."""
        commits = {}
        for _, value in uses():
            if not value.startswith("./"):
                repo = "/".join(value.split("@")[0].split("/")[:2])
                commits.setdefault(repo, set()).add(value.split("@")[1])
        self.assertEqual({repo: len(seen) for repo, seen in commits.items() if len(seen) > 1}, {})

    def test_every_workflow_reads_the_repository_alone(self):
        for path in sorted((GITHUB / "workflows").glob("*.yml")):
            with self.subTest(path.name):
                self.assertRegex(path.read_text(), r"(?m)^permissions:\n  contents: read\n")

    def test_rust_is_rust_toolchain_tomls(self):
        floating = []
        for path in sorted(GITHUB.rglob("*.yml")):
            for line in path.read_text().splitlines():
                if re.search(r"rust-toolchain@|toolchain install (stable|nightly|beta)(?!-)\b", line):
                    floating.append((str(path.relative_to(ROOT)), line.strip()))
        self.assertEqual(floating, [])
        self.assertRegex(channel("rust-toolchain.toml"), r"^\d+\.\d+\.\d+$")

    def test_only_jobs_that_need_their_run_depend_on_it(self):
        top, jobs = code(GITHUB / "workflows" / "ci.yml").split("\njobs:\n")
        # Of what is over the jobs, `env:` and `defaults:` are part of each.
        shared = re.findall(r"^(?:env|defaults):\n(?:[ \n].*\n?)*", top, re.MULTILINE)
        self.assertEqual([block for block in shared if RUN_CONTEXT.search(block)], [])
        parts = re.split(r"^  ([\w-]+):\n", jobs, flags=re.MULTILINE)
        self.assertGreater(len(parts), 20)
        self.assertEqual(
            {job for job, body in zip(parts[1::2], parts[2::2]) if RUN_CONTEXT.search(body)},
            # The first two compare a change's commits; the third stamps binaries with theirs.
            {"changes", "formats", "musl-release"})

    def test_a_job_says_that_it_depends_on_its_run(self):
        """In ci.yml itself: hotbed can't see a run's commit read by an action or a script."""
        # The nightly's alone, whose scheduled runs reuse nothing.
        known = {"scripts/perf_nightly.py", "scripts/run-proptests.py"}
        files = [*GITHUB.glob("actions/**/*"),
                 *(path for path in SCRIPTS.rglob("*") if SCRIPTS / "tests" not in path.parents)]
        reading = {str(path.relative_to(ROOT)) for path in files
                   if path.suffix in {".yml", ".sh", ".py"} and RUN_CONTEXT.search(code(path))}
        self.assertEqual(reading - known, set())

    def test_the_test_hosts_build_with_it(self):
        hosts = subprocess.run(
            ["bash", "-c", 'source "$0"; pinned_version rust',
             SCRIPTS / "lib" / "linux-host-setup.sh"],
            check=True, capture_output=True, text=True).stdout.strip()
        self.assertEqual(hosts, channel("rust-toolchain.toml"))

    def test_falsim_smoke_uses_builtin_autofetch_cache(self):
        ci_text = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        marker = "\n  falsim-smoke:\n"
        self.assertIn(marker, ci_text)
        job = ci_text.split(marker, 1)[1].split("\n  musl-release:\n", 1)[0]
        self.assertNotIn("nix-bin", job.split("packages:", 1)[1].splitlines()[0])
        cache_key = next(line for line in job.splitlines() if "key: falsim-v5-" in line)
        self.assertIn("tools/falsim/Cargo.toml", cache_key)
        self.assertIn("tools/falsim/run_kvm_explore.sh", cache_key)
        proc = subprocess.run(
            ["bash", "-n", str(ROOT / "tools" / "falsim" / "run_kvm_explore.sh")],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        # On Linux x86_64, retired FALSIM_REV / FALSIM_GIT_URL pins must fail loudly instead of
        # silently running a different engine version (even when HOTBED_PROJECT is set).
        if os.uname().sysname == "Linux" and os.uname().machine == "x86_64":
            for var, value in (
                ("FALSIM_REV", "v0.10.0"),
                ("FALSIM_GIT_URL", "https://example.invalid/falsim.git"),
            ):
                env = dict(os.environ, HOTBED_PROJECT="cladefs", **{var: value})
                res = subprocess.run(
                    ["bash", str(ROOT / "tools" / "falsim" / "run_kvm_explore.sh")],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 2, res.stderr)
                self.assertIn("FALSIM_REV and FALSIM_GIT_URL are retired", res.stderr)
                self.assertIn("FALSIM_OVERRIDE_FALSIM", res.stderr)


if __name__ == "__main__":
    unittest.main()
