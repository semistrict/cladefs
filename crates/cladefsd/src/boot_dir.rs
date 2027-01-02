// Copyright 2027 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: a daemon's **boot directory** on each of its disks (docs/operating.md, "What is on a
//! disk"): the files of its cells and the replicas it holds as a backup peer, under its boot ID.
//!
//! What is where in them only the daemon that wrote them knows, in memory. So each daemon starts
//! with an empty one, and deletes those of the daemons before it in the background, unread, while it
//! serves ([`delete_earlier`]). Only the part cache, beside them, goes from one daemon to the next.

use crate::Daemon;
use bucket_cell::host_disk::{GRANULE, HostDisk, counted};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// What a boot directory's name begins with, before its daemon's boot ID.
const PREFIX: &str = "boot-";

/// What builds of before 2027-01 kept their cells and replicas in, beside the part cache.
const BEFORE_BOOT_DIRS: [&str; 2] = ["cells", "peer-wal"];

/// How long after a failure an earlier daemon's directory is tried again: twice as long after each,
/// up to [`RETRY_MOST`].
const RETRY: Duration = Duration::from_secs(1);
const RETRY_MOST: Duration = Duration::from_secs(300);

/// Makes the boot directory of the daemon `boot_id` on the disk at `root`, which the caller has
/// locked. One that is there already is another daemon's that drew the same ID: refused.
pub(crate) async fn make(root: &Path, boot_id: u64) -> io::Result<PathBuf> {
    let path = root.join(format!("{PREFIX}{}", base32_id::Short(boot_id)));
    host_fs::aio::create_dir(&path).await?;
    Ok(path)
}

/// What `make` makes on a disk on which `earlier` is what earlier daemons left: on a full one, once
/// enough of that is deleted, as its daemon, which would delete it in the background, has to boot
/// first.
pub(crate) async fn with_room<T>(
    earlier: &mut Vec<PathBuf>,
    make: impl AsyncFn() -> io::Result<T>,
) -> io::Result<T> {
    let mut stays = Vec::new();
    let made = loop {
        let made = make().await;
        let full =
            |err: &io::Error| matches!(err.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT));
        if !made.as_ref().is_err_and(full) {
            break made;
        }
        let Some(path) = earlier.pop() else { break made };
        log::warn!("cladefsd: a full disk: deleting {}, an earlier daemon's", path.display());
        if let Err(err) = host_fs::aio::remove_dir_all(&path).await {
            log::warn!("cladefsd: deleting {}, an earlier daemon's, later: {err}", path.display());
            stays.push(path);
        }
    };
    earlier.append(&mut stays);
    made
}

/// What earlier daemons left on the disk at `root`, which the caller has locked and made no boot
/// directory on yet: so that none of these is a live daemon's, now or later.
pub(crate) async fn earlier(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut earlier = Vec::new();
    let mut entries = host_fs::aio::read_dir(root).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let of_a_boot = name.strip_prefix(PREFIX).and_then(base32_id::parse).is_some();
        if of_a_boot || BEFORE_BOOT_DIRS.contains(&name) {
            earlier.push(entry.path());
        }
    }
    Ok(earlier)
}

/// Deletes what earlier daemons left on `daemon`'s disks, in the background: each disk's on its own,
/// as one may hang.
pub(crate) fn delete_earlier(daemon: &Arc<Daemon>) -> io::Result<()> {
    let Some(pool) = daemon.disk_pool() else { return Ok(()) };
    for (disk, left) in pool.take_earlier() {
        crate::run::service(daemon, "cladefsd earlier daemons' files", move || async move {
            delete_all(&disk, left).await;
        })?;
    }
    Ok(())
}

/// Deletes each of `left` from `disk`, however often that takes.
async fn delete_all(disk: &Arc<HostDisk>, left: Vec<PathBuf>) {
    let mut left: Vec<_> =
        left.into_iter().map(|path| (path, Counted { disk: Arc::clone(disk), bytes: 0 })).collect();
    let mut retry = RETRY;
    loop {
        let mut failed = Vec::new();
        for (path, mut bytes) in left {
            match delete(&path, &mut bytes).await {
                Ok(()) => {
                    bucket_cell::buggify::probe("boot_dir_earlier_deleted");
                    log::info!("cladefsd: deleted {}, an earlier daemon's", path.display());
                }
                Err(err) => {
                    log::warn!(
                        "cladefsd: deleting {}, an earlier daemon's, again in {retry:?}: {err}",
                        path.display()
                    );
                    failed.push((path, bytes));
                }
            }
        }
        if failed.is_empty() {
            return;
        }
        bucket_cell::buggify::probe("boot_dir_earlier_retried");
        tokio::time::sleep(retry).await;
        (left, retry) = (failed, (retry * 2).min(RETRY_MOST));
    }
}

/// What is left of an earlier daemon's directory, counted against its disk ([`HostDisk::earlier`]).
struct Counted {
    disk: Arc<HostDisk>,
    bytes: u64,
}

impl Counted {
    fn set(&mut self, bytes: u64) {
        self.disk.earlier.add(bytes);
        self.disk.earlier.sub(self.bytes);
        self.bytes = bytes;
    }

    /// `bytes` of it are gone: of those counted at most, as what fails while it is counted, or is
    /// counted twice, is another number then.
    fn gone(&mut self, bytes: u64) {
        let gone = bytes.min(self.bytes);
        self.disk.earlier.sub(gone);
        self.bytes -= gone;
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.gone(self.bytes);
    }
}

/// Deletes `path` and all in it, counting in `left` what of it is there still. What fails holds
/// nothing else up: the first failure is what it answers.
async fn delete(path: &Path, left: &mut Counted) -> io::Result<()> {
    let mut failed = None;
    let mut bytes = 0u64;
    let mut all = Walk::of(path);
    loop {
        match all.next().await {
            Ok(Some(found)) => bytes = bytes.saturating_add(found.counted()),
            Ok(None) => break,
            Err(err) => failed = failed.or(Some(err)),
        }
    }
    left.set(bytes);
    // The counting above alone done, as on a disk slower than its daemon's guests fill it.
    if bucket_cell::buggify!(0.25) {
        bucket_cell::buggify::hold(Duration::from_secs(5)).await;
    }
    let mut all = Walk::of(path);
    loop {
        let found = match all.next().await {
            Ok(Some(found)) => found,
            Ok(None) => break,
            Err(err) => {
                failed = failed.or(Some(err));
                continue;
            }
        };
        let removed = match &found {
            _ if bucket_cell::buggify!(0.01) => Err(io::Error::from_raw_os_error(libc::EIO)),
            Found::File(path, _) => host_fs::aio::remove_file(path).await,
            Found::Dir(path) => host_fs::aio::remove_dir(path).await,
        };
        match removed {
            Err(err) if err.kind() != io::ErrorKind::NotFound => failed = failed.or(Some(err)),
            _ => left.gone(found.counted()),
        }
    }
    failed.map_or(Ok(()), Err)
}

/// What a [`Walk`] finds.
enum Found {
    /// A file of so many bytes, or a link, which is never followed.
    File(PathBuf, u64),
    /// A directory, all in it found before.
    Dir(PathBuf),
}

impl Found {
    /// What it takes of its disk, as a cell's files are counted.
    fn counted(&self) -> u64 {
        match self {
            Found::File(_, len) => counted(*len),
            Found::Dir(_) => GRANULE,
        }
    }
}

/// Everything at and below a path: a directory after what is in it, so that each can be removed as
/// it is found. What is gone by the time it is looked at is passed over, as is what a look failed
/// at once the failure is answered: [`Walk::next`] goes on with the rest.
struct Walk {
    /// What is left to look at, the next one last.
    steps: Vec<Step>,
}

enum Step {
    Look(PathBuf),
    /// A directory, what is in it being above this step.
    Leave(PathBuf),
}

impl Walk {
    fn of(path: &Path) -> Walk {
        Walk { steps: vec![Step::Look(path.to_owned())] }
    }

    async fn next(&mut self) -> io::Result<Option<Found>> {
        while let Some(step) = self.steps.pop() {
            let path = match step {
                Step::Leave(path) => return Ok(Some(Found::Dir(path))),
                Step::Look(path) => path,
            };
            let meta = match host_fs::aio::symlink_metadata(&path).await {
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                meta => meta?,
            };
            if !meta.is_dir() {
                return Ok(Some(Found::File(path, meta.len())));
            }
            let mut entries = host_fs::aio::read_dir(&path).await?;
            self.steps.push(Step::Leave(path));
            while let Some(entry) = entries.next_entry().await? {
                self.steps.push(Step::Look(entry.path()));
            }
        }
        Ok(None)
    }
}

#[cfg(all(test, not(madsim)))]
mod tests {
    use super::*;
    use bucket_cell::host_disk::Sample;

    fn disk() -> Arc<HostDisk> {
        HostDisk::in_memory(|| Sample { size: 1 << 30, free: 1 << 30, used: 0 })
    }

    /// Hostile names and links: only earlier daemons' directories go, and nothing that a link in
    /// them, or in their place, leads to.
    #[tokio::test]
    async fn only_earlier_daemons_directories_go_and_no_link_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (root, outside) = (dir.path().join("disk"), dir.path().join("outside"));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("kept"), b"kept").unwrap();
        let earlier_boot = root.join(format!("{PREFIX}{}", base32_id::Short(7)));
        std::fs::create_dir_all(earlier_boot.join("cells/a/b")).unwrap();
        std::fs::write(earlier_boot.join("cells/a/b/data"), vec![1u8; 10_000]).unwrap();
        std::os::unix::fs::symlink(&outside, earlier_boot.join("cells/link")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("cells")).unwrap();
        let kept = ["part-cache", "boot-", "boot-of mine", "booting", "volume.sb"];
        for name in kept {
            std::fs::create_dir(root.join(name)).unwrap();
        }

        let left = earlier(&root).await.unwrap();
        let ours = make(&root, 9).await.unwrap();
        assert!(make(&root, 9).await.is_err(), "another daemon's boot directory taken");
        let disk = disk();
        disk.earlier.add(1);
        delete_all(&disk, left).await;

        assert_eq!(disk.earlier.get(), 1, "what went is counted still");
        assert!(ours.exists() && !earlier_boot.exists());
        assert!(std::fs::symlink_metadata(root.join("cells")).is_err(), "the link is there still");
        assert!(kept.iter().all(|name| root.join(name).exists()));
        assert_eq!(std::fs::read(outside.join("kept")).unwrap(), b"kept");
    }

    /// A daemon boots on a disk that earlier ones left full: as much of theirs goes first as makes
    /// room, and the rest is left for later.
    #[tokio::test]
    async fn earlier_daemons_directories_make_room_on_a_full_disk() {
        let root = tempfile::tempdir().unwrap();
        let of = |boot| root.path().join(format!("{PREFIX}{}", base32_id::Short(boot)));
        for boot in 1..=3 {
            std::fs::create_dir_all(of(boot).join("cells")).unwrap();
        }
        let gone = root.path().join("gone");
        let full = async || match of(2).exists() {
            true => Err(io::Error::from_raw_os_error(libc::ENOSPC)),
            false => Ok(()),
        };
        let mut left = vec![of(1), of(2), gone, of(3)];
        with_room(&mut left, full).await.unwrap();
        assert!(of(1).exists() && !of(2).exists() && !of(3).exists());
        assert_eq!(left[0], of(1));

        let never = async || io::Result::<()>::Err(io::Error::from_raw_os_error(libc::ENOSPC));
        assert!(with_room(&mut left, never).await.is_err());
        let read_only = async || io::Result::<()>::Err(io::Error::from_raw_os_error(libc::EROFS));
        let mut left = vec![of(4)];
        std::fs::create_dir(of(4)).unwrap();
        assert!(with_room(&mut left, read_only).await.is_err());
        assert!(of(4).exists() && left == [of(4)], "deleted for no room");
    }

    /// What can't be deleted yet counts against the disk until it can.
    #[tokio::test(start_paused = true)]
    async fn what_cant_be_deleted_yet_counts_until_it_goes() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("boot-3");
        let held = left.join("held");
        std::fs::create_dir_all(&held).unwrap();
        std::fs::write(held.join("data"), vec![1u8; 10_000]).unwrap();
        let may_write = |mode| {
            std::fs::set_permissions(&held, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        may_write(0o500);
        if std::fs::write(held.join("probe"), b"").is_ok() {
            // Root writes wherever it likes.
            return;
        }
        let disk = disk();
        let deleting = tokio::spawn({
            let (disk, left) = (Arc::clone(&disk), left.clone());
            async move { delete_all(&disk, vec![left]).await }
        });
        tokio::time::sleep(RETRY * 2).await;
        assert_eq!(disk.earlier.get(), counted(10_000) + 2 * GRANULE);
        assert_eq!(disk.taken(), disk.earlier.get());
        may_write(0o700);
        deleting.await.unwrap();
        assert!(!left.exists());
        assert_eq!(disk.earlier.get(), 0);
    }
}
