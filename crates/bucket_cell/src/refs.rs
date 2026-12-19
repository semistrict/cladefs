// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Single owner of delimiter (`/`) listings of `<C>refs/` for a cell (boards 18874, 18881, 18894).
//!
//! Every keeper kind ([`layout::Keeper`]: fork reference, ephemeral reference, reader pin, mirror
//! hold, mirror pin) and any future unknown keeper under `<C>refs/<at>/` collapses into a single
//! `<C>refs/<at>/` common-prefix entry. Because handoffs (ephemeral migration, ephemeral promotion,
//! and mirror pin to fork reference transfer) write the new key under `<C>refs/<at>/` before
//! retiring the old key, `<C>refs/<at>/` stays non-empty throughout the handoff and never vanishes
//! across listing pages (`writerPrefixes` / `passPrefixes`), unlike a flat key-by-key listing of
//! `<C>refs/` or `<C>refs/<at>/`.

use crate::bucket::{self, Bucket, Listing, Page, Refused};
use crate::layout::{self, CellId};
use std::collections::BTreeSet;

/// Result of a delimiter (`/`) listing of `<C>refs/` for one cell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListedRefs {
    /// Every valid origin segment `at` whose `<C>refs/<at>/` prefix is present.
    pub ats: BTreeSet<u64>,
    /// The first unrecognized object directly under `<C>refs/` or malformed prefix, if any.
    /// Callers deciding deletion or abandonment must fail closed when `Some`.
    pub unrecognized: Option<String>,
}

impl ListedRefs {
    /// Returns whether `<C>refs/` holds neither any `<at>/` prefix nor any unrecognized entry.
    pub fn is_empty(&self) -> bool {
        self.ats.is_empty() && self.unrecognized.is_none()
    }

    /// Returns whether `<C>refs/` may still hold origin `at` — failing closed on any unrecognized
    /// direct object or malformed prefix under `<C>refs/`.
    pub fn holds(&self, at: u64) -> bool {
        self.unrecognized.is_some() || self.ats.contains(&at)
    }

    fn extend(&mut self, page: Self) {
        self.ats.extend(page.ats);
        if self.unrecognized.is_none() {
            self.unrecognized = page.unrecognized;
        }
    }
}

/// Parses one delimiter listing page of `<C>refs/` for `cell`.
///
/// Every valid [`layout::Keeper`] and any future unknown key under `<C>refs/<at>/` produces a
/// `<C>refs/<at>/` common prefix whose `at` is kept. Any direct object under `<C>refs/` or any
/// prefix whose `<at>` segment is malformed is flagged as `unrecognized` so callers fail closed.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn parse_page(cell: CellId, listing: &Listing) -> ListedRefs {
    let mut parsed = ListedRefs::default();
    if let Some(first_obj) = listing.objects.first() {
        parsed.unrecognized = Some(first_obj.key.clone());
    }
    for prefix in &listing.prefixes {
        match layout::referenced_at(cell, prefix) {
            Some(at) => {
                parsed.ats.insert(at);
            }
            None => {
                if parsed.unrecognized.is_none() {
                    parsed.unrecognized = Some(prefix.clone());
                }
            }
        }
    }
    parsed
}

/// Lists `<C>refs/` by delimiter (`/`), retrying transient errors until complete.
pub async fn list(bucket: &impl Bucket, cell: CellId) -> Result<ListedRefs, Refused> {
    let prefix = layout::references(cell);
    let mut combined = ListedRefs::default();
    let mut after: Option<String> = None;
    loop {
        let page = Page { after: after.as_deref(), max: bucket::LIST_PAGE };
        let listing = bucket::list_delimited_page(bucket, &prefix, page).await?;
        combined.extend(parse_page(cell, &listing));
        match listing.next {
            Some(next) => after = Some(next),
            None => return Ok(combined),
        }
    }
}

/// Lists `<C>refs/` by delimiter (`/`), paginating with at most `max_attempts` per page so optional
/// background work (such as writer inline cleanup) fails fast during sustained outages.
#[cfg(feature = "full")]
pub async fn list_bounded(
    bucket: &impl Bucket,
    cell: CellId,
    max_attempts: u32,
) -> Result<ListedRefs, bucket::Error> {
    let prefix = layout::references(cell);
    let mut combined = ListedRefs::default();
    let mut after: Option<String> = None;
    loop {
        let listing =
            list_delimited_bounded(bucket, &prefix, after.as_deref(), max_attempts).await?;
        combined.extend(parse_page(cell, &listing));
        match listing.next {
            Some(next) => after = Some(next),
            None => return Ok(combined),
        }
    }
}

#[cfg(feature = "full")]
async fn list_delimited_bounded(
    bucket: &impl Bucket,
    prefix: &str,
    after: Option<&str>,
    max_attempts: u32,
) -> Result<Listing, bucket::Error> {
    let mut attempt = 0u32;
    loop {
        let page = Page { after, max: bucket::LIST_PAGE };
        match bucket.list_delimited(prefix, page).await {
            Ok(listing) => return Ok(listing),
            Err(err @ (bucket::Error::Refused(_) | bucket::Error::Unsupported)) => return Err(err),
            Err(err) => {
                attempt = attempt.saturating_add(1);
                if attempt >= max_attempts {
                    return Err(err);
                }
                bucket.pause(attempt).await;
            }
        }
    }
}

/// Returns whether `<C>refs/` holds any prefix or direct object, streaming delimited pages and
/// stopping at the first non-empty page while following `next` across empty cloud pages.
pub async fn has_any(bucket: &impl Bucket, cell: CellId) -> Result<bool, Refused> {
    let prefix = layout::references(cell);
    let mut after: Option<String> = None;
    loop {
        let page = Page { after: after.as_deref(), ..Page::FIRST };
        let listing = bucket::list_delimited_page(bucket, &prefix, page).await?;
        if !listing.objects.is_empty() || !listing.prefixes.is_empty() {
            return Ok(true);
        }
        let Some(next) = listing.next else { return Ok(false) };
        after = Some(next);
    }
}

/// Lists direct objects under `<parent>/refs/<at>/` in a single delimiter page (`Page::FIRST`),
/// returning `Ok(None)` (fail closed) whenever:
/// - the backend reports the listing as incoherent (`listing.incoherent`: local `readdir`-to-`stat`
///   vanished entry, or directory-bucket multi-page fold; board 18999),
/// - the listing spans more than one page (`listing.next.is_some()`) or reaches
///   [`bucket::LIST_PAGE`] entries,
/// - any direct object parses as [`layout::Kind::Unknown`], or
/// - any common prefix under `<parent>/refs/<at>/` is not a recognized origin sub-prefix.
///
/// Legacy fallback for pre-ratchet staged heads only: storage v10+ staged heads decide
/// abandonment with a single atomic `GET` on the per-child keeper instead of listing.
pub async fn list_origin_single_page(
    bucket: &impl Bucket,
    parent: CellId,
    at: u64,
) -> Result<Option<Vec<bucket::Meta>>, Refused> {
    let prefix = layout::origin(parent, at);
    let listing = bucket::list_delimited_page(bucket, &prefix, Page::FIRST).await?;
    let total = listing.objects.len().saturating_add(listing.prefixes.len());
    if listing.incoherent || listing.next.is_some() || total >= bucket::LIST_PAGE {
        return Ok(None);
    }
    if listing.prefixes.iter().any(|p| !layout::is_known_origin_subprefix(parent, at, p)) {
        return Ok(None);
    }
    if listing.objects.iter().any(|meta| matches!(layout::kind(&meta.key), layout::Kind::Unknown)) {
        return Ok(None);
    }
    Ok(Some(listing.objects))
}

#[cfg(all(test, feature = "full"))]
mod tests {
    use super::*;
    use crate::bucket::PutMode;
    use crate::testing::{Direct, SimBucket};
    use bytes::Bytes;

    #[test]
    fn list_origin_single_page_fails_closed_on_unknown_object_or_subprefix() {
        futures::executor::block_on(async {
            let parent = layout::test_cell(1);
            let child = layout::test_cell(2);
            let at = 7;

            // Known fork ref + known sub-prefixes succeed.
            let bucket = Direct(SimBucket::new());
            bucket
                .put(&layout::reference(parent, at, child), Bytes::new(), PutMode::Create)
                .await
                .unwrap();
            bucket
                .put(&layout::reader_pin(parent, at, 1), Bytes::new(), PutMode::Create)
                .await
                .unwrap();
            bucket
                .put(&layout::pin(parent, at, 2), Bytes::new(), PutMode::Create)
                .await
                .unwrap();
            bucket
                .put(&layout::hold(parent, at, 1, 3), Bytes::new(), PutMode::Create)
                .await
                .unwrap();
            let listed = list_origin_single_page(&bucket, parent, at).await.unwrap();
            assert!(listed.is_some(), "known fork ref + known sub-prefixes should pass");

            // Unknown direct object under `<parent>/refs/<at>/` fails closed.
            let unknown_obj = format!("{}future.keeper", layout::origin(parent, at));
            bucket.put(&unknown_obj, Bytes::new(), PutMode::Create).await.unwrap();
            assert_eq!(
                list_origin_single_page(&bucket, parent, at).await.unwrap(),
                None,
                "unknown direct object under refs/<at>/ must fail closed"
            );
            bucket.delete(&unknown_obj).await.unwrap();
            assert!(list_origin_single_page(&bucket, parent, at).await.unwrap().is_some());

            // Unknown sub-prefix under `<parent>/refs/<at>/` fails closed.
            let unknown_sub = format!("{}future-kind/item", layout::origin(parent, at));
            bucket.put(&unknown_sub, Bytes::new(), PutMode::Create).await.unwrap();
            assert_eq!(
                list_origin_single_page(&bucket, parent, at).await.unwrap(),
                None,
                "unknown sub-prefix under refs/<at>/ must fail closed"
            );
        });
    }

    #[cfg(not(madsim))]
    #[test]
    fn local_listing_marks_vanished_entry_incoherent() {
        let _guard = fail::FailScenario::setup();
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file://{}", dir.path().display());
        let bucket = crate::object_bucket::ObjectBucket::from_url(&url).unwrap();
        let parent = layout::test_cell(1);
        let child = layout::test_cell(4);
        let at = 1;
        let key_42 = layout::ephemeral_reference(parent, at, 42, child);
        let key_40 = layout::ephemeral_reference(parent, at, 40, child);
        let path_42 = dir.path().join(&key_42);
        let path_40 = dir.path().join(&key_40);

        futures::executor::block_on(async {
            bucket.put(&key_42, Bytes::new(), PutMode::Create).await.unwrap();
            let p40 = path_40.clone();
            let p42 = path_42.clone();
            let fired = std::sync::atomic::AtomicBool::new(false);
            fail::cfg_callback("local::scan_before_stat", move || {
                if !fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    // Simulate migration 42 -> 40 between readdir and stat(42).
                    std::fs::write(&p40, b"").unwrap();
                    std::fs::remove_file(&p42).unwrap();
                }
            })
            .unwrap();
            let prefix = layout::origin(parent, at);
            let page = bucket::list_delimited_page(&bucket, &prefix, Page::FIRST).await.unwrap();
            assert!(
                page.incoherent,
                "Local must mark listing incoherent when an entry vanishes before stat"
            );
            assert!(
                page.objects.is_empty(),
                "vanished 42 and newly-added 40 were both missed in the raw scan"
            );

            // Re-arm and verify `list_origin_single_page` fails closed (`Ok(None)`).
            std::fs::remove_file(&path_40).unwrap();
            bucket.put(&key_42, Bytes::new(), PutMode::Create).await.unwrap();
            let fired2 = std::sync::atomic::AtomicBool::new(false);
            fail::cfg_callback("local::scan_before_stat", move || {
                if !fired2.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    std::fs::write(&path_40, b"").unwrap();
                    std::fs::remove_file(&path_42).unwrap();
                }
            })
            .unwrap();
            assert_eq!(
                list_origin_single_page(&bucket, parent, at).await.unwrap(),
                None,
                "list_origin_single_page must fail closed on incoherent local listing"
            );
            fail::remove("local::scan_before_stat");
        });
    }

    #[cfg(not(madsim))]
    #[test]
    fn directory_adapter_marks_folded_short_pages_incoherent() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            // `ObjectBucket::as_directory()` over an S3 server with 2-entry pages folds multiple
            // backend pages into one short response (< LIST_PAGE, next = None) and must mark
            // `Listing::incoherent = true` so `list_origin_single_page` fails closed.
            let server = crate::s3_server::S3Server::start(None);
            server.set_list_page_limit(2);
            let url = "s3://cladefs/dir-fold";
            let reached = crate::object_bucket::reach(
                url,
                server.options(),
                &crate::client::Client::DEFAULT,
            )
            .unwrap();
            let bucket = crate::object_bucket::ObjectBucket::reached(reached).as_directory();
            let parent = layout::test_cell(1);
            let at = 3;
            for i in 1..=3 {
                bucket
                    .put(
                        &layout::reference(parent, at, layout::test_cell(10 + i)),
                        Bytes::new(),
                        PutMode::Create,
                    )
                    .await
                    .unwrap();
            }
            let prefix = layout::origin(parent, at);
            let page = bucket::list_delimited_page(&bucket, &prefix, Page::FIRST).await.unwrap();
            assert!(page.next.is_none());
            assert_eq!(page.objects.len(), 3);
            assert!(
                page.incoherent,
                "directory adapter folding 2 backend pages must mark listing incoherent"
            );
            assert_eq!(
                list_origin_single_page(&bucket, parent, at).await.unwrap(),
                None,
                "list_origin_single_page must fail closed on folded directory listing"
            );
        });
    }
}
