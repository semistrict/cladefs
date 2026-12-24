// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What a guest's runs of xfstests' `check` came to, read from what it printed, and whether that
//! is as expected.

use std::collections::{BTreeMap, BTreeSet};

/// The runs of `check` of one guest, together.
#[derive(Debug, Default, PartialEq)]
pub struct Outcome<'a> {
    /// The tests the guest gave `check` ([`super::ASKED`]).
    pub asked: BTreeSet<&'a str>,
    /// Those `check` says it got to, the skipped ones too.
    pub reached: BTreeSet<&'a str>,
    /// Those that skipped themselves, each with its reason.
    pub skipped: BTreeMap<&'a str, &'a str>,
    pub failed: BTreeSet<&'a str>,
}

impl<'a> Outcome<'a> {
    pub fn read(stdout: &'a str) -> Self {
        let mut outcome = Self::default();
        for line in stdout.lines() {
            for (prefix, tests) in [
                (super::ASKED, &mut outcome.asked),
                ("Ran: ", &mut outcome.reached),
                ("Failures: ", &mut outcome.failed),
            ] {
                if let Some(said) = line.strip_prefix(prefix) {
                    tests.extend(said.split_whitespace());
                }
            }
            if let Some((test, why)) = line.split_once("[not run]")
                && let Some(test) = test.split_whitespace().next()
            {
                outcome.skipped.insert(test, why.trim());
            }
        }
        outcome
    }

    /// Whether every test asked for was reached, those that failed are of `known`, those of
    /// `known` that ran failed, and each skipped one's reason holds one of `skips`; else all that
    /// isn't so. A skip for a reason nobody looked at is coverage lost unseen: board 19691.
    pub fn verdict(&self, known: &[&str], skips: &[&str]) -> Result<(), String> {
        let mut wrong = Vec::new();
        if self.asked.is_empty() {
            wrong.push("the guest asked xfstests for no test".to_owned());
        }
        let unreached: Vec<_> = self.asked.difference(&self.reached).collect();
        if !unreached.is_empty() {
            wrong.push(format!("never reached: {unreached:?}"));
        }
        let unknown: Vec<_> = self.failed.iter().filter(|test| !known.contains(test)).collect();
        if !unknown.is_empty() {
            wrong.push(format!("failed, not known to: {unknown:?}"));
        }
        let passed: Vec<_> = (known.iter())
            .filter(|test| {
                self.reached.contains(*test)
                    && !self.failed.contains(*test)
                    && !self.skipped.contains_key(*test)
            })
            .collect();
        if !passed.is_empty() {
            wrong.push(format!("known to fail, and passed: take them from the list: {passed:?}"));
        }
        let unseen: Vec<_> = (self.skipped.iter())
            .filter(|(_, why)| !skips.iter().any(|skip| why.contains(skip)))
            .map(|(test, why)| format!("  {test}: {why}"))
            .collect();
        if !unseen.is_empty() {
            wrong.push(format!("skipped for a reason not known:\n{}", unseen.join("\n")));
        }
        if self.reached.len() == self.skipped.len() {
            wrong.push("every test skipped itself".to_owned());
        }
        if wrong.is_empty() { Ok(()) } else { Err(wrong.join("\n")) }
    }
}

#[cfg(test)]
mod tests {
    use super::Outcome;

    /// Two batches, as `check` prints them.
    const SAID: &str = "\
XFSTESTS_ASKED generic/001 generic/470
generic/001         3s
generic/470        [not run] This test requires a valid $LOGWRITES_DEV
Ran: generic/001 generic/470
Not run: generic/470
Passed all 2 tests
XFSTESTS_ASKED xfs/004 xfs/005
xfs/004        - output mismatch (see /xfstests/results//xfs/004.out.bad)
xfs/005         1s
Ran: xfs/004 xfs/005
Failures: xfs/004
Failed 1 of 2 tests
";
    const KNOWN: [&str; 1] = ["xfs/004"];
    const SKIPS: [&str; 1] = ["$LOGWRITES_DEV"];

    fn verdict(stdout: &str, known: &[&str], skips: &[&str]) -> Result<(), String> {
        Outcome::read(stdout).verdict(known, skips)
    }

    #[test]
    fn what_is_known_passes() {
        assert_eq!(verdict(SAID, &KNOWN, &SKIPS), Ok(()));
        // A known failure of another part, or one that skipped itself, isn't one that passed.
        assert_eq!(verdict(SAID, &["xfs/004", "xfs/900", "generic/470"], &SKIPS), Ok(()));
    }

    #[test]
    fn what_is_not_known_fails_by_name() {
        for (known, skips, said) in [
            (&[][..], &SKIPS[..], "failed, not known to: [\"xfs/004\"]"),
            (&["xfs/004", "xfs/005"], &SKIPS, "take them from the list: [\"xfs/005\"]"),
            (&KNOWN, &[], "generic/470: This test requires a valid $LOGWRITES_DEV"),
        ] {
            let why = verdict(SAID, known, skips).unwrap_err();
            assert!(why.contains(said), "{why}");
        }
    }

    #[test]
    fn a_check_cut_short_fails() {
        // It died in the second batch, its summary unsaid: a mount refused, the guest gone.
        let cut = SAID.split_once("Ran: xfs/004").unwrap().0;
        assert_eq!(
            verdict(cut, &KNOWN, &SKIPS),
            Err("never reached: [\"xfs/004\", \"xfs/005\"]".to_owned())
        );
        assert!(verdict("", &KNOWN, &SKIPS).is_err());
    }
}
