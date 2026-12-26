// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Which of xfstests' tests a guest runs, from the group lists xfstests' build makes of its tests
//! (`tests/<dir>/group.list`: a test's number, then its groups).

/// The tests `picks` names, each a test (`generic/013`) or a group (`clone`), of the directories
/// of `lists`, each its name and its group.list: each once, in the lists' order. Of a group, none
/// of `excluded`; a test named runs whatever `excluded` says. Fails on a pick that names nothing,
/// so that a group or test renamed upstream isn't silently left out.
pub fn select(
    lists: &[(&str, String)],
    picks: &[&str],
    excluded: &[&str],
) -> Result<Vec<String>, String> {
    let tests: Vec<(String, Vec<&str>)> = lists
        .iter()
        .flat_map(|(dir, list)| {
            list.lines().filter(|line| !line.starts_with('#')).filter_map(move |line| {
                let mut words = line.split_whitespace();
                Some((format!("{dir}/{}", words.next()?), words.collect()))
            })
        })
        .collect();
    let picked = |(test, groups): &(String, Vec<&str>), pick: &str| {
        test == pick || (groups.contains(&pick) && !excluded.contains(&test.as_str()))
    };
    if let Some(nothing) = picks.iter().find(|pick| !tests.iter().any(|test| picked(test, pick))) {
        return Err(format!("{nothing} names no test nor group of xfstests' to run"));
    }
    Ok(tests
        .iter()
        .filter(|test| picks.iter().any(|pick| picked(test, pick)))
        .map(|(test, _)| test.clone())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::select;

    fn lists() -> [(&'static str, String); 2] {
        [
            ("generic", "# made\n\n001 rw auto quick\n013 auto\n470 auto quick dax\n".into()),
            ("ext4", "001 auto quick\n550 auto quick dax\n".into()),
        ]
    }

    #[test]
    fn picks_are_groups_and_tests_each_once() {
        let pick = |picks: &[&str]| select(&lists(), picks, &["ext4/550"]);
        assert_eq!(
            pick(&["dax", "quick", "generic/013"]).unwrap(),
            ["generic/001", "generic/013", "generic/470", "ext4/001"]
        );
        assert_eq!(pick(&["ext4/550"]).unwrap(), ["ext4/550"]);
    }

    #[test]
    fn a_pick_of_nothing_fails() {
        for nothing in ["generic/999", "clone", "qui"] {
            assert!(select(&lists(), &["quick", nothing], &[]).unwrap_err().contains(nothing));
        }
        // Every test of the group excluded.
        assert!(select(&lists(), &["dax"], &["generic/470", "ext4/550"]).is_err());
    }
}
