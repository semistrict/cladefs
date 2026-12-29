// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The storage version, and the ratchet that says which one a bucket's hosts write (doc-28).
//!
//! The storage version numbers what cladefs stores as a whole: it rises by one with any change of
//! a stored format. Each bucket says, in its metadata (`bucket_cell::metadata`), the version its
//! hosts write now. A new build doesn't raise that by being started: it goes on writing what the
//! build before it reads, until the bucket is ratcheted (`cladefsctl ratchet`, or a boot under
//! `[bucket] ratchet = "latest"`). So hosts of both builds run side by side, and an upgrade can be
//! rolled back, until then.
//!
//! A build reads [`OLDEST_STORAGE`]`..=`[`CURRENT_STORAGE`], and writes [`CURRENT_STORAGE`] and the
//! one before it, no older ([`OLDEST_WRITABLE_STORAGE`]).
//!
//! **To add version `N`**: raise [`CURRENT_STORAGE`] to it and the changed family's `current`, keep
//! the writer of `N - 1`, choose between the two by the bucket's [`Ratchet`], and delete the writer
//! of `N - 2`. The readers of every version from [`OLDEST_STORAGE`] stay.

use std::sync::atomic::{AtomicU64, Ordering};

/// The oldest storage version this build reads. Every older one was dropped before cladefs held
/// anyone's data (the user, 2026-12-22 and 2026-12-24, hotbed questions 742 and 744); a bucket at
/// 13 is converted once, with its hosts stopped, by `cladefsctl sweep-storage`. It never rises
/// again without the user's agreement.
pub const OLDEST_STORAGE: u32 = 14;

/// The storage version that `cladefsctl sweep-storage` converts a bucket from, to
/// [`CURRENT_STORAGE`], and that nothing else reads (`bucket_cell::upgrade`).
pub const CONVERTED_STORAGE: u32 = 13;

/// The newest storage version this build reads and writes.
///
/// 14: `bucket layout` 46, `cell directory` 22, `block device` 3, `snapshot extent state` 3,
/// `extent frame` 3: the first, whose every earlier version was dropped. A cell's record names the
/// one local directory that is the cell, and a hand-over is one write of it.
///
/// 15: `bucket layout` 47: a persistent cell's record names the open host process
/// (`Record::open_host`), cleared on clean close, and `hosts/<id>/{ping,pong}` challenger-writes
/// leases confirm whether an unclosed host process is still alive.
pub const CURRENT_STORAGE: u32 = 15;

/// The oldest storage version this build writes: the one before its current, if it reads that
/// (the user, 2026-12-17).
pub const OLDEST_WRITABLE_STORAGE: u32 = write_floor(OLDEST_STORAGE, CURRENT_STORAGE);

/// The oldest storage version a build reading `oldest..=current` writes.
const fn write_floor(oldest: u32, current: u32) -> u32 {
    assert!(oldest <= current);
    if current > oldest { current - 1 } else { oldest }
}

/// Why a bucket isn't written at its storage version, or isn't ratcheted to another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GateError {
    #[error(
        "the bucket is at storage version {gated}, which this build doesn't read: with every host \
         and collector of it stopped, convert it with `cladefsctl sweep-storage`, which takes one \
         at version {CONVERTED_STORAGE}"
    )]
    Unread { gated: u32 },
    #[error(
        "the bucket is at storage version {gated}, and this build writes none below \
         {OLDEST_WRITABLE_STORAGE}: raise it with `cladefsctl ratchet` once every host runs a \
         build that reads version {OLDEST_WRITABLE_STORAGE}"
    )]
    BelowWriteFloor { gated: u32 },
    #[error(
        "the bucket is at storage version {gated}, newer than this build's {CURRENT_STORAGE}: \
         run a build that writes it"
    )]
    AheadOfBuild { gated: u32 },
    #[error("a bucket at storage version {current} is never lowered, to {requested}")]
    CannotDowngrade { current: u32, requested: u32 },
    #[error(
        "this build ratchets no bucket to storage version {requested}: it writes \
         {OLDEST_WRITABLE_STORAGE} to {CURRENT_STORAGE}"
    )]
    NotWritable { requested: u32 },
}

/// Checks that this build reads storage version `gated`, a bucket's: what every host opening one
/// asks first.
pub fn check_readable_storage(gated: u32) -> Result<(), GateError> {
    if gated > CURRENT_STORAGE {
        Err(GateError::AheadOfBuild { gated })
    } else if gated < OLDEST_STORAGE {
        Err(GateError::Unread { gated })
    } else {
        Ok(())
    }
}

/// Checks that this build writes at storage version `gated`, a bucket's: what every writer of a
/// stored object asks first.
pub fn check_writable_storage(gated: u32) -> Result<(), GateError> {
    check_readable_storage(gated)?;
    if gated < OLDEST_WRITABLE_STORAGE { Err(GateError::BelowWriteFloor { gated }) } else { Ok(()) }
}

/// Checks that a bucket at storage version `from` may be ratcheted to `to`: one this build writes,
/// no lower than it is at.
pub fn check_ratchet(from: u32, to: u32) -> Result<(), GateError> {
    check_readable_storage(from)?;
    if !(OLDEST_WRITABLE_STORAGE..=CURRENT_STORAGE).contains(&to) {
        Err(GateError::NotWritable { requested: to })
    } else if to < from {
        Err(GateError::CannotDowngrade { current: from, requested: to })
    } else {
        Ok(())
    }
}

/// The storage version a bucket's hosts write, as a host last read it from the bucket: shared by
/// all that writes to the bucket there, each asking it as it encodes an object, so that a bucket
/// ratcheted is written at its new version with no restart.
///
/// Each host has its own (`bucket_cell::Host`), and each bucket open on it its own, never a static:
/// simulated hosts share a process.
///
/// It only rises, from the first version told of its bucket ([`Ratchet::raise`]), as a bucket does:
/// so the answer of a read long in coming, from before a ratchet, lowers nothing a later one raised.
#[derive(Debug)]
pub struct Ratchet(
    /// One more than the version its bucket is at; 0 until that is read.
    AtomicU64,
);

impl Ratchet {
    /// One of a bucket at `storage`, whatever this build writes: [`Ratchet::check_writable`] is a
    /// writer's to ask, as a bucket this build doesn't write may be read.
    pub const fn at(storage: u32) -> Self {
        Self(AtomicU64::new(storage as u64 + 1))
    }

    /// One of a bucket not read yet, taken to be at this build's current version, as an empty one
    /// is formatted.
    pub const fn unread() -> Self {
        Self(AtomicU64::new(0))
    }

    /// The storage version its bucket was read at, if it was read (one atomic load).
    #[inline]
    pub fn read(&self) -> Option<u32> {
        // Of a u32, as every writer of it makes it.
        self.0.load(Ordering::Acquire).checked_sub(1).map(|storage| storage as u32)
    }

    /// The storage version its bucket is at.
    #[inline]
    pub fn storage(&self) -> u32 {
        self.read().unwrap_or(CURRENT_STORAGE)
    }

    /// Takes in that its bucket was read at `storage`. Returns whether that is news: the first
    /// version read, or a higher one. One past this build's current is refused, and changes
    /// nothing: a cell open already goes on being written as before, which a newer build reads.
    pub fn raise(&self, storage: u32) -> Result<bool, GateError> {
        if storage > CURRENT_STORAGE {
            return Err(GateError::AheadOfBuild { gated: storage });
        }
        let raised = u64::from(storage) + 1;
        Ok(self.0.fetch_max(raised, Ordering::AcqRel) < raised)
    }

    /// [`check_writable_storage`] of the version its bucket is at, which it returns.
    pub fn check_writable(&self) -> Result<u32, GateError> {
        let storage = self.storage();
        check_writable_storage(storage)?;
        Ok(storage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_writes_its_version_and_the_one_before() {
        assert_eq!(write_floor(13, 13), 13);
        assert_eq!(write_floor(13, 14), 13);
        assert_eq!(write_floor(13, 15), 14);
        assert_eq!(write_floor(1, u32::MAX), u32::MAX - 1);
    }

    #[test]
    fn a_bucket_out_of_the_writers_range_is_refused_saying_what_to_do() {
        for gated in crate::adversarial::boundary_u32s(CURRENT_STORAGE) {
            let checked = check_writable_storage(gated);
            assert_eq!(Ratchet::at(gated).check_writable(), checked.map(|()| gated));
            if (OLDEST_WRITABLE_STORAGE..=CURRENT_STORAGE).contains(&gated) {
                assert_eq!(checked, Ok(()));
            } else if gated < OLDEST_STORAGE {
                assert_eq!(checked, Err(GateError::Unread { gated }));
                let said = checked.unwrap_err().to_string();
                assert!(said.contains("cladefsctl sweep-storage"), "{said}");
            } else if gated < OLDEST_WRITABLE_STORAGE {
                assert_eq!(checked, Err(GateError::BelowWriteFloor { gated }));
                let said = checked.unwrap_err().to_string();
                assert!(said.contains("cladefsctl ratchet"), "{said}");
            } else {
                assert_eq!(checked, Err(GateError::AheadOfBuild { gated }));
            }
        }
    }

    #[test]
    fn a_ratchet_only_rises_and_only_to_what_the_build_writes() {
        for from in crate::adversarial::boundary_u32s(CURRENT_STORAGE) {
            for to in crate::adversarial::boundary_u32s(CURRENT_STORAGE) {
                let may = from >= OLDEST_STORAGE
                    && from <= to
                    && (OLDEST_WRITABLE_STORAGE..=CURRENT_STORAGE).contains(&to);
                assert_eq!(check_ratchet(from, to).is_ok(), may, "{from} to {to}");
                let ratchet = Ratchet::unread();
                let mut at = None;
                for read in [from, to] {
                    let raised = ratchet.raise(read);
                    if read > CURRENT_STORAGE {
                        assert_eq!(raised, Err(GateError::AheadOfBuild { gated: read }));
                    } else {
                        // The first version read is news, even below this build's.
                        assert_eq!(raised, Ok(at.is_none_or(|at| read > at)));
                        at = at.max(Some(read));
                    }
                    assert_eq!(ratchet.storage(), at.unwrap_or(CURRENT_STORAGE));
                }
            }
        }
        assert_eq!(
            check_ratchet(CURRENT_STORAGE + 1, CURRENT_STORAGE),
            Err(GateError::AheadOfBuild { gated: CURRENT_STORAGE + 1 })
        );
    }
}
