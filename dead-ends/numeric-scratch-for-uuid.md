# Holding a temporary numeric version while publishing a UUID

**Tried:** 2026-12-17, board 18822, b0007b9bf0, review 1417.
**Idea:** Reuse the live fork's temporary version to keep an exact writer cut alive during upload.
**Result:** A crash after acknowledgement can leave a numeric version behind. With a retention window of two, the next snapshot keeps the temporary ID and drops the previous user snapshot.
**Why it's dead:** Only the running uploader knows which names are temporary. A new writer sees an ordinary numeric version, and fencing the unfinished UUID cannot remove it.
**Reopen if:** The stored format can distinguish temporary names through recovery and exclude them from retention. A UUID can already use a segment boundary without a numeric name.
