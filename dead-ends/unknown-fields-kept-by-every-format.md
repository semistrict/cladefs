# Every stored format keeps the fields it doesn't know, so that a field needs no new version

**Tried:** 2026-12-15 to 2026-12-23, board 17515 to 17520; PR #277 (`t3/formats-keep-unknown-fields`) with a wire codec of its own, then PR #355 (`t3/formats-keep-unknown-fields-prost`) on a vendored prost with tokio-rs/prost#1340.
Both closed unmerged.
**Idea:** A newer build adds a field with no version bump, and an older build that rewrites or copies the object keeps it, as bucket metadata does.
Most bumps of the bucket layout had only added an optional field, each with a frozen decoder and a gate of its own.
**Result:** It worked: #355 passed CI and its reviews.
But it was about 21,800 lines, some 7,200 of them the vendored prost, as prost drops unknown fields.
It moved the bucket layout and the cell directory from bincode to protobuf, and every type decoded had to carry what it didn't know, which cost two bugs on the way:
- Kept inline, the fields made a head 1,352 bytes where it was 896, and `gc_explain_test` overflowed its 2 MiB stack.
- Gathered in the parent instead, they outlived the nested value they came with: a new WAL peer got the old one's (hotbed review 1611).
  **Why it's dead:** The user's decision, 2026-12-23: not to do it.
  A field added stays a new version.
  **Reopen if:** The user asks for it.
  Start from #355 then, with each nested value owning its own unknown fields behind one pointer.
