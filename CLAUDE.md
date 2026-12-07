<CRITICAL_INSTRUCTION>

## Tasks live on the board

This project's tasks are on Hotbed's board (`hotbed board`), project `cladefs`. Backlog.md and the
Vercel Board (`vb`) are retired: there is no `backlog/`, and neither `backlog` nor `vb` is to be run.

Before any task action (finding, filing, claiming, noting, finishing), read the hotbed memory
`board-tasks` (`hotbed memory get board-tasks`) and follow it: claim a task before working it,
write as your bound Hotbed session (never `--as claude`), cite tasks by board ID
(`board 3012`) or, for tasks from Backlog.md, by their `TASK-N`.

AGENTS.md holds the project's rules; read all of it. How work is done here (builds and tests on
hotbed, pull requests and reviews, questions, the board) is in the cladefs hotbed memories that
`hotbed session start` lists: read each one whose summary applies.

## On-disk formats are frozen

All persistent on-disk and bucket formats are now frozen (board 10033, `formats/`). **Any** change
to a frozen format requires **explicit user approval directly in conversation** (not a hotbed
question), and **backwards compatibility with all stored data is required** — every later build must
read all previously stored versions. Read AGENTS.md's **Frozen formats** before touching any format.

## Never accidentally revert `vendor/firecracker`

`vendor/firecracker` is a git submodule. After pulling, merging, or rebasing in an older worktree,
its checkout stays at the old commit and `git add -A` / `git add .` / `git commit -a` will silently
revert `vendor/firecracker` on `main` (`b781ff302`, `dc265368e`). **Stage explicit paths only**,
check `git diff --cached -- vendor/firecracker` before committing, and run
`git submodule update --init vendor/firecracker` if it shows modified unintentionally.

</CRITICAL_INSTRUCTION>
