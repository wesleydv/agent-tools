---
title: "work note: progress notes on a record, shown on resume"
systems: [work]
priority: medium
status: open
brief: IDEAS.md
created: 2026-12-26
---

After compaction, or in a later session, `work start <slug>` shows the named files but not what was tried or what comes next.

- `work note <slug> "text"` appends a line with the time to a new `notes` file in the record; `start` prints the notes when it resumes one. Older versions ignore the extra file.
- Suggested content, in the help text: what works and how that was checked, what failed and why, decisions, the next step.
- `done` deletes the record and its notes. Print them once more then, so anything lasting can go in the commit body or a log entry.
- Take the lock (`Store::lock`). End-to-end tests: append, resume, two notes at once.
