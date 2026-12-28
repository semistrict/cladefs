#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Run one unittest module and fail if it defines or runs zero tests (boards 18920, 19961)."""

import importlib
import sys
import unittest


def main() -> int:
    if len(sys.argv) < 2:
        sys.stderr.write("usage: run_unittest.py MODULE [unittest args...]\n")
        return 2
    module_name = sys.argv[1]
    module = importlib.import_module(module_name)
    suite = unittest.defaultTestLoader.loadTestsFromModule(module)
    if suite.countTestCases() == 0:
        sys.stderr.write(f"run_unittest.py: {module_name} defines 0 unittest cases\n")
        return 1
    program = unittest.main(module=module, argv=[sys.argv[0], *sys.argv[2:]], exit=False)
    if program.result.testsRun == 0:
        sys.stderr.write(f"run_unittest.py: {module_name} ran 0 tests\n")
        return 1
    return 0 if program.result.wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
