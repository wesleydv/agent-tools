---
title: "work: handle linked worktrees, and report on them"
systems: [work]
priority: high
status: open
brief: IDEAS.md
created: 2026-12-26
---

Records are shared by a repo's worktrees, but dirty files are read only in the current one. Seen in a throwaway repo on 2026-12-26:

- `work done` run from the main checkout closes a record whose file is still dirty in another worktree.
- `status` and `check` (so the watcher too) don't see dirty files in other worktrees.
- A file named in one worktree can't be committed from another, although it is a separate copy.

To do:

- A record remembers the worktree it was started in (new `meta` key; a record without it means "unknown", so old records stay readable). Ownership is per worktree plus path. Decide what resuming a record from another worktree does.
- `done` checks the record's own worktree. `status` and `check` look at all of them.
- `status` labels each linked worktree: dirty, unmerged commits, merged, stale. Read-only: it never removes one. When git can't tell, say so instead of calling it clean.
- An agent that commits with plain git in its own worktree has no record: report its worktree, don't call every file an orphan.
- End-to-end tests with a real linked worktree for each case above.
