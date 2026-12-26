---
title: "Optional agent hook that refuses git --no-verify"
systems: [work]
priority: low
status: open
brief: IDEAS.md
created: 2026-12-26
---

The denylist and message rules are git hooks, so `git commit --no-verify` (or `-n`, or `-c core.hooksPath=…`) skips them. Only prose forbids that now.

- An optional adapter like `rjob _guard`: a `PreToolUse` command that denies those forms and names `work commit` instead. The core keeps working without it.
- It stops the usual ways an agent writes this, not a determined bypass; say so in the README.
- Don't refuse lookalikes: `-n` on other git commands, the words inside a commit message or a heredoc. `src/rjob/guard.rs` already splits shell commands; reuse that.
- Unit tests for denied and allowed forms.
