# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for scripts/blaze.sh (optional Indexable Blaze wrapper)."""

import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

from script import SCRIPTS

ROOT = SCRIPTS.parent
BLAZE_SH = SCRIPTS / "blaze.sh"


def make_exe(path: Path, body: str) -> Path:
    path.write_text(body)
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


class BlazeWrapperTest(unittest.TestCase):
    def test_passthrough_sets_cladefs_env_defaults_without_clobbering(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake = make_exe(
                tmp_path / "fake-blaze",
                "#!/usr/bin/env bash\n"
                'printf "args=%s\\n" "$*"\n'
                'printf "headroom=%s\\n" "${CLADEFSD_HEADROOM:-}"\n'
                'printf "peer_tls=%s\\n" "${CLADEFSD_PEER_TLS:-}"\n'
                'printf "commit=%s\\n" "${CLADEFS_BUILD_COMMIT:-}"\n'
                'printf "home=%s\\n" "${BLAZE_HOME:-}"\n',
            )
            env = {
                "PATH": os.environ["PATH"],
                "HOME": str(tmp_path),
                "BLAZE_BIN": str(fake),
            }
            res = subprocess.run(
                [str(BLAZE_SH), "check", "-p", "formats"],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            out = dict(line.split("=", 1) for line in res.stdout.strip().splitlines())
            self.assertEqual(out["args"], "check -p formats")
            self.assertEqual(out["headroom"], "0")
            self.assertTrue(out["peer_tls"].endswith("/crates/cladefs/tests/peer-tls"))
            self.assertNotEqual(out["commit"], "")
            self.assertEqual(out["home"], str(tmp_path / ".blaze"))

            # Caller-supplied values must not be overwritten.
            env.update({
                "CLADEFSD_HEADROOM": "512",
                "CLADEFSD_PEER_TLS": "/custom/tls",
                "CLADEFS_BUILD_COMMIT": "deadbeef",
                "BLAZE_HOME": str(tmp_path / "custom-blaze"),
            })
            res2 = subprocess.run(
                [str(BLAZE_SH), "check"],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            out2 = dict(line.split("=", 1) for line in res2.stdout.strip().splitlines())
            self.assertEqual(out2["headroom"], "512")
            self.assertEqual(out2["peer_tls"], "/custom/tls")
            self.assertEqual(out2["commit"], "deadbeef")
            self.assertEqual(out2["home"], str(tmp_path / "custom-blaze"))

    def test_missing_binary_fails_hard_with_install_hint(self):
        with tempfile.TemporaryDirectory() as tmp:
            env = {
                "PATH": os.environ["PATH"],
                "HOME": tmp,
            }
            res = subprocess.run(
                [str(BLAZE_SH), "check"],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("scripts/blaze.sh install", res.stderr)

    def test_x86_64_linux_install_refuses_explicitly_without_override(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_bin = tmp_path / "bin"
            fake_bin.mkdir()
            make_exe(
                fake_bin / "uname",
                "#!/usr/bin/env bash\n"
                'if [[ ${1:-} == -m ]]; then echo x86_64; else echo Linux; fi\n',
            )
            env = {
                "PATH": f"{fake_bin}:{os.environ['PATH']}",
                "HOME": str(tmp_path),
            }
            res = subprocess.run(
                [str(BLAZE_SH), "install"],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("no working x86_64-unknown-linux-gnu release", res.stderr)
            self.assertIn("#3407", res.stderr)

    def test_eval_reports_summary_and_enforces_timeout(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake = make_exe(
                tmp_path / "fake-blaze",
                "#!/usr/bin/env bash\n"
                'case "${1:-}" in\n'
                '  --version) echo "blaze 0.0-fake" ;;\n'
                '  check)\n'
                '    if [[ ${2:-} == --help ]]; then echo "help"; exit 0; fi\n'
                '    if [[ ${3:-} == slow_pkg ]]; then sleep 5; exit 0; fi\n'
                '    echo "0 errors"\n'
                '    ;;\n'
                '  test) echo "test result: ok" ;;\n'
                '  *) exit 0 ;;\n'
                'esac\n',
            )
            env = {
                "PATH": os.environ["PATH"],
                "HOME": str(tmp_path),
                "BLAZE_BIN": str(fake),
                "CLADEFS_BUILD_COMMIT": "test-commit",
            }
            res = subprocess.run(
                [str(BLAZE_SH), "eval", "--crates", "synthetic_pkg slow_pkg", "--timeout", "1"],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("synthetic_pkg: check_cold=0(", res.stdout)
            self.assertIn("check_warm=0(", res.stdout)
            self.assertIn("test=0(", res.stdout)
            self.assertIn("slow_pkg: check_cold=124(", res.stdout)
            self.assertIn("command timed out after 1s", res.stdout)
            self.assertIn("workspace: check=0(", res.stdout)


if __name__ == "__main__":
    unittest.main()
