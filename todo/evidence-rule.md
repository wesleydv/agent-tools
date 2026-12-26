---
title: "Workflow template: evidence before \"done\""
systems: [repo]
priority: medium
status: open
brief: IDEAS.md
created: 2026-12-26
---

`templates/AGENTS-workflow.md` says work is done when it is committed, but not that the agent must have checked it works.

- One rule, short: before committing, run the check that proves the claim, read its output, and say what was run. When nothing can be checked, say that.
- Test the wording on agents before spreading it: the same task a few times without the rule, then with it. If they already do it without the rule, don't add it.
- Same text in README (The workflow), then in each project's AGENTS.md through its own workflow.
