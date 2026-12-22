// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs's own: the version of each family of formats cladefs stores, and its one check (doc-28).
//!
//! A family is the formats one writer writes together: a bucket's objects, a cell directory's
//! files. It has one version number, which every object of it says. A build reads and writes that
//! version alone, and refuses every other, older or newer, by name. A family declares itself once:
//!
//! ```
//! pub const FORMAT: formats::Format = formats::Format::new("cell directory", 22);
//! ```

pub mod adversarial;

/// The version of what cladefs stores as a whole: raised with any family's, and recorded in each
/// bucket's metadata, so that startup warns if a bucket holds objects from another storage version.
pub const STORAGE: u32 = 13;

/// Parse the ASCII decimal digits after an exact prefix. A sign is never part of a format.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn header_version(line: &str, prefix: &str) -> Option<u32> {
    parse_u32(line.strip_prefix(prefix)?)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn parse_u32(digits: &str) -> Option<u32> {
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // None rejects a format outside the range of a u32.
    digits.parse().ok()
}

/// A family of formats, and the version of it this build reads and writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    /// What it is, in words: in every refusal.
    pub name: &'static str,
    /// The one version read and written.
    pub version: u32,
}

impl Format {
    pub const fn new(name: &'static str, version: u32) -> Self {
        Self { name, version }
    }

    /// `found`, the version an object says, if this build reads it: every reader's one check.
    pub fn check(&self, found: u32) -> Result<u32, Refused> {
        if found == self.version { Ok(found) } else { Err(Refused { format: *self, found }) }
    }
}

/// An object of a version of its family this build doesn't read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{} version {found}: this build reads version {} alone", format.name, format.version)]
pub struct Refused {
    pub format: Format,
    pub found: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_other_version_is_refused_by_name() {
        const FORMAT: Format = Format::new("test family", 3);
        assert_eq!(FORMAT.check(3), Ok(3));
        for found in [0, 1, 2, 4, u32::MAX] {
            assert_eq!(FORMAT.check(found), Err(Refused { format: FORMAT, found }));
        }
        assert_eq!(
            FORMAT.check(2).unwrap_err().to_string(),
            "test family version 2: this build reads version 3 alone"
        );
    }
}
