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
    /// What each run said that doesn't add up, so that the rest can't be relied on.
    unsound: Vec<String>,
}

/// One run of `check`.
#[derive(Default, PartialEq)]
struct Run<'a> {
    /// Which of the guest's runs it is, and of how many: `2/5`.
    place: &'a str,
    asked: BTreeSet<&'a str>,
    reached: BTreeSet<&'a str>,
    skipped: BTreeMap<&'a str, &'a str>,
    /// Those its summary says skipped themselves.
    not_run: BTreeSet<&'a str>,
    failed: BTreeSet<&'a str>,
    /// Its exit status: one, unless lines were lost.
    exits: Vec<&'a str>,
}

impl<'a> Run<'a> {
    /// What it said, from its [`super::ASKED`] line to the next's.
    fn read(lines: &[&'a str]) -> Self {
        let mut run = Self::default();
        for line in lines {
            if let Some(asked) = line.strip_prefix(super::ASKED) {
                let mut words = asked.split_whitespace();
                run.place = words.next().unwrap_or_default();
                run.asked.extend(words);
            }
            for (prefix, tests) in [
                ("Ran: ", &mut run.reached),
                ("Not run: ", &mut run.not_run),
                ("Failures: ", &mut run.failed),
            ] {
                if let Some(said) = line.strip_prefix(prefix) {
                    tests.extend(said.split_whitespace());
                }
            }
            if let Some(status) = line.strip_prefix(super::EXITED) {
                run.exits.push(status.trim());
            }
            if let Some((test, why)) = line.split_once("[not run]")
                && let Some(test) = test.split_whitespace().next()
            {
                run.skipped.insert(test, why.trim());
            }
        }
        run
    }

    /// What of it doesn't add up, `place` being where it stands among the runs read: a run whose
    /// lines are lost, all of them or enough for it to read as a part of the last, leaves the others
    /// at a place not theirs, or of more than there are. `check` says what ran, what skipped itself and what failed one
    /// after the other as it ends: dying in between, it leaves a list out, and its exit status
    /// alone tells. A skip's reason stands on the test's own line, which its summary knows of.
    fn unsound(&self, place: &str) -> Vec<String> {
        let mut wrong = Vec::new();
        if self.place != place {
            wrong.push(format!("run {place} of check, by those read, says it is {:?}", self.place));
        }
        let status = if self.failed.is_empty() { "exit status: 0" } else { "exit status: 1" };
        if self.exits != [status] {
            wrong.push(format!(
                "check, given {:?} first, ended with {:?}, not [{status:?}], {} of its tests failed",
                self.asked.first(),
                self.exits,
                self.failed.len()
            ));
        }
        let reasons: BTreeSet<_> = self.skipped.keys().copied().collect();
        let differ: Vec<_> = self.not_run.symmetric_difference(&reasons).collect();
        if !differ.is_empty() {
            wrong.push(format!("skipped with no reason read, or not in the summary: {differ:?}"));
        }
        wrong
    }
}

impl<'a> Outcome<'a> {
    pub fn read(stdout: &'a str) -> Self {
        let lines: Vec<&str> = stdout.lines().collect();
        let mut runs: Vec<_> =
            lines.chunk_by(|_, next| !next.starts_with(super::ASKED)).map(Run::read).collect();
        // What came before the first is the guest's own.
        runs.retain(|run| *run != Run::default());
        let mut outcome = Self::default();
        let of = runs.len();
        for (at, run) in runs.into_iter().enumerate() {
            outcome.unsound.extend(run.unsound(&format!("{}/{of}", at + 1)));
            outcome.asked.extend(run.asked);
            outcome.reached.extend(run.reached);
            outcome.skipped.extend(run.skipped);
            outcome.failed.extend(run.failed);
        }
        outcome
    }

    /// How many tests ran, and didn't skip themselves.
    pub fn ran(&self) -> usize {
        self.reached.iter().filter(|test| !self.skipped.contains_key(*test)).count()
    }

    /// Whether every run of `check` adds up, every test asked for was reached, those that failed are
    /// of `known`, those of `known` that ran failed, and each skipped one's reason, or its name, a
    /// colon and its reason, begins with one of `skips`; else all that isn't so. A skip for a reason
    /// nobody looked at is coverage lost unseen (board 19691).
    pub fn verdict(&self, known: &[&str], skips: &[&str]) -> Result<(), String> {
        let mut wrong = self.unsound.clone();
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
            .map(|(test, why)| (why, format!("{test}: {why}")))
            .filter(|(why, named)| {
                !skips.iter().any(|skip| why.starts_with(skip) || named.starts_with(skip))
            })
            .map(|(_, named)| format!("  {named}"))
            .collect();
        if !unseen.is_empty() {
            wrong.push(format!("skipped for a reason not known:\n{}", unseen.join("\n")));
        }
        if self.ran() == 0 {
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
XFSTESTS_ASKED 1/2 generic/001 generic/470
generic/001         3s
generic/470        [not run] This test requires a valid $LOGWRITES_DEV
Ran: generic/001 generic/470
Not run: generic/470
Passed all 2 tests
XFSTESTS_EXIT exit status: 0
XFSTESTS_ASKED 2/2 ext4/004 ext4/005
ext4/004        - output mismatch (see /xfstests/results//ext4/004.out.bad)
ext4/005         1s
Ran: ext4/004 ext4/005
Failures: ext4/004
Failed 1 of 2 tests
XFSTESTS_EXIT exit status: 1
";
    const KNOWN: [&str; 1] = ["ext4/004"];
    const SKIPS: [&str; 1] = ["This test requires a valid $LOGWRITES_DEV"];

    fn verdict(stdout: &str, known: &[&str], skips: &[&str]) -> Result<(), String> {
        Outcome::read(stdout).verdict(known, skips)
    }

    #[test]
    fn what_is_known_passes() {
        assert_eq!(verdict(SAID, &KNOWN, &SKIPS), Ok(()));
        // A known failure of another part, or one that skipped itself, isn't one that passed.
        assert_eq!(verdict(SAID, &["ext4/004", "ext4/900", "generic/470"], &SKIPS), Ok(()));
    }

    #[test]
    fn what_is_not_known_fails_by_name() {
        for (known, skips, said) in [
            (&[][..], &SKIPS[..], "failed, not known to: [\"ext4/004\"]"),
            (&["ext4/004", "ext4/005"], &SKIPS, "take them from the list: [\"ext4/005\"]"),
            (&KNOWN, &[], "generic/470: This test requires a valid $LOGWRITES_DEV"),
        ] {
            let why = verdict(SAID, known, skips).unwrap_err();
            assert!(why.contains(said), "{why}");
        }
    }

    #[test]
    fn a_skip_is_known_by_how_its_reason_begins() {
        assert_eq!(verdict(SAID, &KNOWN, &["generic/470: This test requires"]), Ok(()));
        for skip in ["$LOGWRITES_DEV", "generic/47: This test", "ext4/470: This test requires"] {
            let why = verdict(SAID, &KNOWN, &[skip]).unwrap_err();
            assert!(why.contains("generic/470: This test requires"), "{skip}: {why}");
        }
    }

    /// Wherever the last run is cut off, or its exit alone says it died, the case fails.
    #[test]
    fn a_check_cut_short_fails() {
        let last = SAID.rfind("XFSTESTS_ASKED").unwrap();
        let cuts = SAID.match_indices('\n').filter(|&(at, _)| at > last && at + 1 < SAID.len());
        for (at, _) in cuts {
            assert!(verdict(&SAID[..=at], &KNOWN, &SKIPS).is_err(), "cut at {:?}", &SAID[..=at]);
        }
        let killed = SAID.split_once("Failures: ").unwrap().0;
        for status in ["signal: 9 (SIGKILL)", "exit status: 1"] {
            let why = verdict(&format!("{killed}XFSTESTS_EXIT {status}\n"), &[], &SKIPS);
            assert!(why.unwrap_err().contains(status));
        }
    }

    /// Whatever stretch of lines is lost, a whole run's or the end of one and the start of the next
    /// among them, the case fails, unless they say nothing of how a test ended.
    #[test]
    fn a_stretch_of_lines_lost_fails() {
        let lines: Vec<&str> = SAID.lines().collect();
        let says_nothing = |line: &&str| {
            ["generic/001 ", "ext4/00", "Passed ", "Failed "].iter().any(|it| line.starts_with(it))
        };
        for from in 0..lines.len() {
            for to in from + 1..=lines.len() {
                if lines[from..to].iter().all(says_nothing) {
                    continue;
                }
                let said = [&lines[..from], &lines[to..]].concat().join("\n");
                assert!(verdict(&said, &KNOWN, &SKIPS).is_err(), "lost {from}..{to}: {said}");
            }
        }
    }

    /// Two runs that read as one, with one exit status and more tests reached than asked for.
    #[test]
    fn runs_merged_by_lost_lines_fail() {
        let merged = "\
XFSTESTS_ASKED 1/2 generic/001
Ran: generic/001
Ran: generic/002
XFSTESTS_EXIT exit status: 0
";
        let why = verdict(merged, &[], &[]).unwrap_err();
        assert!(why.contains("run 1/1 of check, by those read, says it is \"1/2\""), "{why}");
    }

    #[test]
    fn a_skip_whose_reason_is_lost_fails() {
        let lost = SAID.replace("[not run] This test requires a valid $LOGWRITES_DEV", "");
        let why = verdict(&lost, &KNOWN, &SKIPS).unwrap_err();
        assert!(why.contains("no reason read, or not in the summary: [\"generic/470\"]"), "{why}");
    }
}
