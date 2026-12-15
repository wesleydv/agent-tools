---
title: "Move rjob (long remote jobs as systemd units) into this repo as a second binary"
systems: [rjob]
priority: low
status: open
brief: ROADMAP.md
created: 2026-11-22
---

Last of the moves, in a quiet window: sessions in its current project route every shell call through its guard. The detail on its current home and coupling is in servers' brief `agent-tools-more-tools.md` (owner-only).

- Cargo workspace here: `work` and `rjob` as two binaries.
- **Import fresh, no `git subtree split`:** its history has the other project's commit messages (hosts, incidents). Rewrite tests and examples with made-up hosts.
- Allowed hosts from `~/.config/agent-tools/rjob.toml` (per machine), not compiled in.
- The Claude Code hook entry points (`_guard`, `_arm`, `_session-start`) stay as subcommands documented as the Claude adapter. Without them `rjob status`/`check` still work, there are just no wake-ups; say so in the README. Unverified: whether opencode/agy sessions manage fine without them.
- The old project keeps its `bin/rjob` as a shim to the installed binary, with a fallback to its in-repo build until one real job has run through the new one; then remove the in-repo copy.

## Re-checked 2026-12-16 (the brief says its facts rot)

- **A second project now uses it for real.** Since December it runs long OCR batches as rjob units
  on the same GPU host, through its own wrapper: the wrapper fetches the input, queues the jobs
  (one at a time, survives restarts) and starts each as a named unit. The multi-repo motivation is
  no longer hypothetical. The wrapper's fetching and queueing stay on that project's side; what
  moves is the rjob core.
- **The wake gap is concrete now.** The start message promises "you're woken when it ends", but the
  only wake path is the Claude Code `asyncRewake` hook. An opencode-driven session passes its
  session id as the owning session, yet nothing on the machine delivers the wake: the job runs, the
  record updates, and the session learns of it only when it next checks. Before the move, either
  give non-Claude sessions a wake path or make the promise honest for them (the no-record case
  already says "nobody is woken"; the wrong-tool case should say so too).
- rjob itself has not changed since 2026-11-17, so the inventory above still stands.
