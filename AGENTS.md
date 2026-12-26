# AGENTS.md: agent-tools

This repo builds `work`, the shared git workflow tool for the owner's projects, and
`rjob` (`src/rjob/`), which runs their long remote jobs.
Read [README.md](README.md) first: it is the
reference that agents in those projects follow.

- **Rust, and it must stay clean:** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`
  and `cargo test` all pass before every commit (CI runs the same).
- **Every behaviour change gets an end-to-end test** in `tests/cli.rs` (the real `work`
  against a throwaway repo) or `tests/rjob.rs` (the real `rjob` with a fake `ssh`).
  The projects depend on these tools' behaviour, not just on their compiling.
- **Nothing project-specific here.** No paths, names or content from the projects:
  those go in each project's `.work.toml`, and rjob's hosts in
  `~/.config/agent-tools/rjob.toml`. Examples and tests use made-up names. This repo is on
  GitHub and some projects are not: nothing from a private project may leak into it, not even its name.
- **Compatibility:** projects pin a minimum with `requires` in `.work.toml`. Bump the
  version in `Cargo.toml` for any change a project relies on; keep the record format
  (`<git-common-dir>/work/<slug>/meta|snapshot|files`) readable by older versions,
  or say so in the commit. The same goes for rjob's `~/.rjob/jobs/`: a watcher of an older
  version may still run.
- After a change: `cargo install --path . --root ~/.local` to update this Mac.
- This repo follows its own workflow (README, The workflow): `work commit` with explicit
  files, a body on any change to `src/`, no attribution trailers.
- **Ideas from other projects** are in [IDEAS.md](IDEAS.md): the source, the commit reviewed, what
  was taken or left out, and how to check for updates. Building on one? Read the original first.
- **Open work** is in `todo/<slug>.md`, one file per item, in the same front-matter format the
  projects use (quoted `title`, `systems`, `priority`, `status`, `brief`, `created`); `ls todo/`
  until `work todo` exists. Only what is left; `git rm` the file in the commit that finishes it.
  Todos here are public: no project names beyond "servers", no hosts, no paths.
