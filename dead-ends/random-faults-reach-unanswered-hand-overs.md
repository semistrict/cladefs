# Random disk faults or lost packets to have a hand-over taken and never answered

**Tried:** 2026-12-26, board 20042, as corpus schedules of the simulator (`crates/cladefs/tests/sim/corpus.rs`), never landed.
**Idea:** the simulator's heal phase must settle a hand-over that its target took without saying so, and a promotion cut short just past its `promoting` marker.
Faults the simulator already has should reach both: a disk failing 3 % of its calls while the target installs, or 15 % of packets lost on the answer's way.
**Result:** each schedule handed over, or promoted, six cells.
Under disk faults, 0 of 20 schedules left a hand-over taken and unanswered with its source restarted, and 0 of 20 a promotion past its marker.
Under lost packets, none of the 35 schedules (of 60) that ran to their end did.
A `buggify!` site after the marker, firing in one try in ten, reached the promotion in 9 of 100.
**Why it's dead:** each window is one step among dozens that the same fault may hit, and nearly always an earlier one fails first and ends the hand-over cleanly.
**Reopen if:** the simulator can aim a fault at one call or one message, in which case that beats a site in production code.
