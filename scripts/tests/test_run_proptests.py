# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for scripts/run-proptests.py discovery and target resolution."""

from pathlib import Path
import tempfile
import unittest

import script

RUNNER = script.load("run-proptests")


class Discovery(unittest.TestCase):

    def test_extracts_block_and_inline_proptests_while_ignoring_comments_and_strings(self):
        src = r'''
// proptest! { #[test] fn commented_out() {} }
/*
proptest! {
    /* nested */
    #[test]
    fn block_commented() {}
}
*/
const EXAMPLE: &str = "proptest! { #[test] fn in_string() {} }";
const RAW: &str = r##"proptest! { #[test] fn in_raw_string() {} }"##;

proptest! {
    #![proptest_config(ProptestConfig::default())]

    /// Doc comment with a brace `{` and `proptest!`.
    #[test]
    fn roundtrip_block(x in any::<u64>()) {
        let brace = '{';
        let _ = (x, brace);
    }

    #[test]
    #[should_panic]
    fn panics_on_bad(x in any::<u8>()) {
        panic!("{x}");
    }
}

#[test]
fn inline_proptest_wrapper() {
    proptest!(|(x in any::<u32>())| {
        prop_assert_eq!(x, x);
    });
}

#[test]
fn ordinary_unit_test() {
    assert_eq!(1 + 1, 2);
}
'''
        self.assertEqual(
            RUNNER.extract_proptest_fns(src),
            {"roundtrip_block", "panics_on_bad", "inline_proptest_wrapper"},
        )

    def test_excludes_separately_hunted_hostile_test(self):
        src = """
#[test]
fn a_compromised_vm_process_harms_no_tenant_beside_it() {
    proptest!(|(x in any::<u8>())| { let _ = x; });
}
"""
        self.assertEqual(RUNNER.extract_proptest_fns(src), set())

    def test_resolves_standard_isolated_raw_and_integration_targets(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            # Standard cladefs_rust_test crate.
            alpha = root / "crates" / "alpha"
            (alpha / "src").mkdir(parents=True)
            (alpha / "BUILD.bazel").write_text(
                """
# cladefs_rust_test(name = "commented_out_test", isolated = True)
cladefs_rust_test(
    name = "alpha_test",
    crate = ":alpha",
)
""",
                encoding="utf-8",
            )
            (alpha / "src" / "lib.rs").write_text(
                "proptest! { #[test] fn alpha_prop(x in any::<u64>()) { let _ = x; } }\n",
                encoding="utf-8",
            )

            # Isolated cladefs_rust_test + integration test target.
            beta = root / "crates" / "beta"
            (beta / "src").mkdir(parents=True)
            (beta / "tests").mkdir(parents=True)
            (beta / "BUILD.bazel").write_text(
                """
cladefs_rust_test(
    name = "beta_test",
    crate = ":beta",
    isolated = True,
)
cladefs_rust_test(
    name = "beta_extra_test",
    srcs = ["tests/extra.rs"],
    isolated = False,
)
""",
                encoding="utf-8",
            )
            (beta / "src" / "mod.rs").write_text(
                "proptest! { #[test] fn beta_unit_prop(x in any::<u8>()) { let _ = x; } }\n",
                encoding="utf-8",
            )
            (beta / "tests" / "extra.rs").write_text(
                "proptest! { #[test] fn beta_integ_prop(x in any::<u8>()) { let _ = x; } }\n",
                encoding="utf-8",
            )

            # Raw rust_test crate (like unkernel_host).
            gamma = root / "crates" / "gamma"
            (gamma / "src").mkdir(parents=True)
            (gamma / "BUILD.bazel").write_text(
                """
rust_test(
    name = "gamma_test",
    srcs = glob(["src/**/*.rs"]),
)
""",
                encoding="utf-8",
            )
            (gamma / "src" / "cpio.rs").write_text(
                "proptest! { #[test] fn gamma_prop(x in any::<u8>()) { let _ = x; } }\n",
                encoding="utf-8",
            )

            self.assertEqual(
                RUNNER.discover(root),
                {
                    "//crates/alpha:alpha_test": ["alpha_prop"],
                    "//crates/beta:beta_extra_test": ["beta_integ_prop"],
                    "//crates/beta:beta_test_bin": ["beta_unit_prop"],
                    "//crates/gamma:gamma_test": ["gamma_prop"],
                },
            )

    def test_match_compiled_tests_checks_exact_leaf_name(self):
        compiled = [
            "codec::tests::told_and_made_decode_as_encoded",
            "codec::tests::told_and_made_decode_as_encoded_extra",
            "top_level_prop",
        ]
        self.assertEqual(
            RUNNER.match_compiled_tests(
                compiled, ["told_and_made_decode_as_encoded", "top_level_prop"]
            ),
            ["codec::tests::told_and_made_decode_as_encoded", "top_level_prop"],
        )


if __name__ == "__main__":
    unittest.main()
