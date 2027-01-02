// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: what a host keeps of its cells by their directories ([`ByDir`]), while they are here:
//! which it asks no disk for, as the disk may be what failed them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The key of the cell directory at `path`, which may not be there yet: its parent's canonical
/// path and its name, as the parent is there; as it is spelled, if the parent isn't.
pub(crate) fn key(path: &Path) -> PathBuf {
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty());
    // sync host_fs: one look at a path, on a thread told that it blocks.
    let canonical =
        crate::upload::blocking(|| host_fs::canonicalize(parent.unwrap_or(Path::new("."))));
    match (canonical, path.file_name()) {
        (Ok(parent), Some(name)) => parent.join(name),
        _ => path.to_owned(),
    }
}

/// A `T` of each of some of a host's cells, by their directories' canonical paths
/// ([`crate::footprint::Footprint::path`], [`key`]): one cell may be open in two,
/// as another placement takes it here while the first's closes.
pub(crate) struct ByDir<T>(Mutex<BTreeMap<PathBuf, T>>);

impl<T> Default for ByDir<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T: Clone> ByDir<T> {
    fn map(&self) -> MutexGuard<'_, BTreeMap<PathBuf, T>> {
        // Each change is one call on the map, which a panic leaves whole.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set(&self, dir: &Path, of: T) {
        self.map().insert(dir.to_owned(), of);
    }

    pub(crate) fn get(&self, dir: &Path) -> Option<T> {
        self.map().get(dir).cloned()
    }

    pub(crate) fn remove(&self, dir: &Path) -> Option<T> {
        self.map().remove(dir)
    }

    /// Has the one of `dir`, if there is one, be as `change` makes it.
    pub(crate) fn update(&self, dir: &Path, change: impl FnOnce(T) -> T) {
        if let Some(of) = self.map().get_mut(dir) {
            *of = change(of.clone());
        }
    }

    /// Removes the one of `dir`, if `of` says to of it.
    pub(crate) fn remove_if(&self, dir: &Path, of: impl FnOnce(T) -> bool) {
        let mut map = self.map();
        if map.get(dir).cloned().is_some_and(of) {
            map.remove(dir);
        }
    }

    /// Every one, in their directories' order.
    pub(crate) fn all(&self) -> Vec<(PathBuf, T)> {
        self.map().iter().map(|(dir, of)| (dir.clone(), of.clone())).collect()
    }
}
