// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Live memory backends: the daemon's registry of them.

use super::*;

/// Per-daemon registry of active `ServeMemory` handlers keyed by canonical cell directory path.
pub(crate) struct LiveBackends {
    #[cfg(target_os = "linux")]
    pub(super) diagnostics: disk_metrics::Diagnostics,
    #[cfg(target_os = "linux")]
    pub(crate) exports: post_copy::Exports,
    pub(super) next_id: AtomicU64,
    pub(super) entries: Mutex<HashMap<PathBuf, LiveBackendHandle>>,
}

impl LiveBackends {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            diagnostics: disk_metrics::Diagnostics::default(),
            #[cfg(target_os = "linux")]
            exports: post_copy::Exports::default(),
            next_id: AtomicU64::new(1),
            entries: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn get(&self, path: &std::path::Path) -> Option<LiveBackendHandle> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner).get(path).cloned()
    }

    pub(super) fn register(
        &self,
        daemon: &Arc<crate::Daemon>,
        path: PathBuf,
        #[cfg(target_os = "linux")] endpoint: post_copy::Endpoint,
    ) -> Result<LiveGuard, Error> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let handle = LiveBackendHandle {
            id,
            #[cfg(target_os = "linux")]
            endpoint,
        };
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(target_os = "linux")]
        if self.exports.retired() {
            return Err(Error::internal("host retired"));
        }
        if let Some(_previous) = entries.insert(path.clone(), handle) {
            #[cfg(target_os = "linux")]
            self.revoke(&_previous.endpoint);
        }
        Ok(LiveGuard { daemon: Arc::clone(daemon), path, id })
    }

    pub(super) fn unregister(&self, path: &std::path::Path, id: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.get(path).is_some_and(|entry| entry.id == id) {
            #[cfg(target_os = "linux")]
            if let Some(entry) = entries.get(path) {
                self.revoke(&entry.endpoint);
            }
            entries.remove(path);
        }
    }
}

pub(super) struct LiveGuard {
    pub(super) daemon: Arc<crate::Daemon>,
    pub(super) path: PathBuf,
    pub(super) id: u64,
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.daemon.memory_backends.unregister(&self.path, self.id);
    }
}

#[derive(Clone)]
pub(crate) struct LiveBackendHandle {
    #[cfg(target_os = "linux")]
    pub(super) endpoint: post_copy::Endpoint,
    pub(super) id: u64,
}
