# Naming the latest upload as the current version

**Tried:** 2026-12-17, 4248569943 through 1f8d38cd01, PR 240.
**Idea:** Let any host take a read-only snapshot and transfer its protection to a UUIDv7 without involving the writer.
**Result:** The three-host simulation could retain a version across creator loss, but it synced the writer before taking the version. An ordered commit waiting for upload was invisible to the creator.
**Why it's dead:** A bucket reader has no way to establish the writer's current commit. Even a consistent read can be arbitrarily far behind.
**Reopen if:** A caller specifically needs an older uploaded state and can identify the intended commit. Requests for the current version still require the writer.
