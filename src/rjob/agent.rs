//! Which agent owns a job, and how its session is woken.
//!
//! - **Claude Code** runs the watcher itself: its hooks call `rjob _arm`, and exit
//!   code 2 wakes the session (watch.rs).
//! - **OpenCode** has no such hook, but its server takes messages for a session. rjob
//!   starts a detached watcher (`rjob _watch`), which posts what it finds; that
//!   starts the session's agent, also when it was idle.
//! - **Anything else** (another agent, a person) can use every command; nobody is
//!   woken, and `start` and `status` say so.

use crate::state::{self, Entry};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Agent {
    Claude,
    OpenCode,
    /// No session owns the job.
    Nobody,
}

/// The agent a session id belongs to. OpenCode's ids start with `ses_`, Claude Code's
/// are UUIDs, so a record needs no field for it (and older records work too).
pub fn of(session: &str) -> Agent {
    if session.is_empty() {
        Agent::Nobody
    } else if session.starts_with("ses_") {
        Agent::OpenCode
    } else {
        Agent::Claude
    }
}

/// The session rjob is called from; empty when there is none.
pub fn current_session() -> String {
    let var = |k: &str| std::env::var(k).ok();
    pick_session(var("CLAUDE_CODE_SESSION_ID"), var("OPENCODE_SESSION_ID"))
}

/// Claude Code's first: a Claude Code started from an OpenCode shell inherits
/// OpenCode's variable too, and wrappers pass any owner in Claude Code's.
fn pick_session(claude: Option<String>, opencode: Option<String>) -> String {
    [claude, opencode].into_iter().flatten().find(|s| !s.is_empty()).unwrap_or_default()
}

/// Start a detached watcher for an OpenCode session's unwatched jobs.
fn spawn_watcher(session: &str) -> std::io::Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["_watch", session])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Its own process group: it outlives the shell call that started it.
        .process_group(0);
    if let Some(home) = std::env::var_os("HOME") {
        cmd.current_dir(home);
    }
    cmd.spawn().map(|_| ())
}

/// Get the job watched where that is up to rjob. True once its session will be
/// woken; for OpenCode that means a watcher has reached the session and holds the job.
pub fn arm(e: &Entry) -> bool {
    match of(&e.session) {
        Agent::Claude => true, // the hooks do it
        Agent::Nobody => false,
        Agent::OpenCode => {
            if spawn_watcher(&e.session).is_err() {
                return false;
            }
            // The record, not the lock: probing the lock could make the watcher miss it.
            // `reported`: the job was so short that the watcher is done with it already.
            for _ in 0..50 {
                if state::load_run(&e.host, &e.name, &e.run)
                    .is_some_and(|c| c.watcher_pid.is_some() || c.reported)
                {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            false
        }
    }
}

/// Called after every command: replace a lost watcher of this OpenCode session's jobs.
/// (For Claude Code the hooks do the same.)
pub fn rearm() {
    let session = current_session();
    if of(&session) == Agent::OpenCode
        && state::all().iter().any(|e| e.session == session && !e.reported && !crate::watch::watched(e))
    {
        let _ = spawn_watcher(&session);
    }
}

fn opencode() -> PathBuf {
    let on_path = std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.is_absolute() && d.join("opencode").is_file()));
    match std::env::var_os("HOME") {
        Some(home) if !on_path => PathBuf::from(home).join(".opencode/bin/opencode"),
        _ => "opencode".into(),
    }
}

pub enum Sent {
    Ok,
    /// The server answered that it doesn't know the session: retrying is useless.
    NoSession,
    Failed,
}

fn api(args: &[&str]) -> Sent {
    match Command::new(opencode()).arg("api").args(args).stdin(Stdio::null()).output() {
        Ok(o) if o.status.success() => Sent::Ok,
        Ok(o)
            if [&o.stdout, &o.stderr]
                .iter()
                .any(|b| String::from_utf8_lossy(b).contains("SessionNotFoundError")) =>
        {
            Sent::NoSession
        }
        _ => Sent::Failed,
    }
}

pub fn reachable(session: &str) -> bool {
    matches!(api(&["get", &format!("/api/session/{session}")]), Sent::Ok)
}

/// Post `text` to the session as a notification; starts its agent when it is idle.
pub fn post(session: &str, text: &str) -> Sent {
    let body = serde_json::json!({
        "text": text,
        "description": text.lines().next().unwrap_or("rjob"),
    });
    api(&["post", &format!("/api/session/{session}/synthetic"), "--data", &body.to_string()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_of_a_session() {
        assert_eq!(of("ses_d98cfabc8ffeuL6x9e7yYi15JG"), Agent::OpenCode);
        assert_eq!(of("b1907170-1c2d-4e5f-8a9b-0c1d2e3f4a5b"), Agent::Claude);
        assert_eq!(of(""), Agent::Nobody);
    }

    #[test]
    fn owning_session() {
        let s = |v: &str| Some(v.to_string());
        assert_eq!(pick_session(s("uuid"), s("ses_1")), "uuid");
        assert_eq!(pick_session(s(""), s("ses_1")), "ses_1");
        assert_eq!(pick_session(None, s("ses_1")), "ses_1");
        assert_eq!(pick_session(None, None), "");
    }
}
