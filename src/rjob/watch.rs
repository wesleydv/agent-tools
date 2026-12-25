//! The watcher (`rjob _arm`) and the session-start report (`rjob _session-start`).
//! Hooks run them; Claude never does. Hook wiring: README, rjob. For OpenCode
//! sessions rjob starts the same watcher itself, detached (`rjob _watch`, below).
//!
//! `_arm` runs as an `asyncRewake` hook: exit 2 wakes the session and shows
//! stderr. It locks every unwatched job of its session (one lock file per job),
//! polls the hosts, and **always** exits 2 with a message while it holds a job:
//! a job ended or stalled, a check-in is due, a host has been unreachable for
//! 10 min, its own deadline, or a crash (the panic hook). It exits 0 only when
//! there is nothing for it to watch.
//!
//! Two ways a lost watcher is replaced: the `Stop` hook arms one at every turn
//! end, and while the session is idle a **standby** (one per session, armed by
//! any `_arm` that finds all jobs taken) takes over a job whose lock frees.

use crate::agent;
use crate::state::{self, Entry, Remote, Sched, State};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;

/// Under the hooks' `timeout: 86400`: a hook killed by its timeout dies
/// silently, so the watcher ends itself first, with a message.
pub const DEADLINE: i64 = 23 * 3600;
/// A host unreachable this long wakes the session once (until it's back).
pub const UNREACHABLE_WAKE: i64 = 600;
/// SessionStart adopts a job whose owner hasn't armed it for this long and
/// whose lock is free: the owning session is gone.
pub const ADOPT_AFTER: i64 = 900;
/// How often the standby looks for a job whose watcher is gone.
const STANDBY_POLL: u64 = 30;
/// A detached watcher keeps trying this long to deliver a message.
const DELIVER_FOR: i64 = 24 * 3600;

/// When the jobs that run on are watched again; ends a wake message.
const AGAIN_HOOK: &str = "watched again from the end of this turn";
const AGAIN_DETACHED: &str = "still watched";

pub struct HookInput {
    pub session: String,
}

pub fn read_hook_input() -> Result<HookInput, String> {
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s).map_err(|e| format!("reading hook input: {e}"))?;
    let v: serde_json::Value =
        serde_json::from_str(&s).map_err(|e| format!("hook input is not JSON: {e}"))?;
    let session = v["session_id"].as_str().filter(|s| !s.is_empty()).ok_or("hook input has no session_id")?;
    Ok(HookInput { session: session.to_string() })
}

fn lock_path(e: &Entry) -> std::path::PathBuf {
    state::entry_path(&e.host, &e.name).with_extension("lock")
}

fn try_lock_file(path: &std::path::Path) -> Option<File> {
    let f = File::options().create(true).truncate(false).write(true).open(path).ok()?;
    f.try_lock().ok()?;
    Some(f)
}

/// Whether some watcher holds the job's lock right now.
pub fn watched(e: &Entry) -> bool {
    match File::options().create(true).truncate(false).write(true).open(lock_path(e)) {
        Ok(f) => f.try_lock().is_err(), // dropping `f` releases a lock we just took
        Err(_) => false,
    }
}

/// What the watcher does after a poll. Pure, so the rules are unit-tested.
#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// Something to tell: jobs ended or stalled, or a check-in is due.
    Wake,
    /// These hosts have been unreachable for UNREACHABLE_WAKE and weren't reported yet.
    Unreachable(Vec<String>),
    Deadline,
    Wait,
}

/// `unreachable`: host → (since, already reported).
pub fn verdict(now: i64, armed: i64, items: usize, unreachable: &BTreeMap<String, (i64, bool)>) -> Verdict {
    if items > 0 {
        return Verdict::Wake;
    }
    let due: Vec<String> = unreachable
        .iter()
        .filter(|(_, (since, noted))| !noted && now - since >= UNREACHABLE_WAKE)
        .map(|(h, _)| h.clone())
        .collect();
    if !due.is_empty() {
        return Verdict::Unreachable(due);
    }
    if now - armed >= DEADLINE {
        return Verdict::Deadline;
    }
    Verdict::Wait
}

/// Seconds to the next poll: often at first (short jobs), then every 30 s.
pub fn interval(now: i64, armed: i64) -> u64 {
    if now - armed < 120 { 15 } else { 30 }
}

fn last_lines(host: &str, name: &str, n: u32) -> String {
    match crate::ssh(host, &crate::remote::log_script(name, n)) {
        Ok(o) if !o.stdout.trim().is_empty() => {
            let lines: Vec<String> = o.stdout.lines().map(|l| format!("    {}", truncate(l, 200))).collect();
            format!("\n  last output:\n{}", lines.join("\n"))
        }
        _ => String::new(),
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

/// Lock every unwatched, unreported job of `session`. Only the lock holder
/// writes a job's record, so no two processes race on it.
fn grab(session: &str) -> Vec<(Entry, File)> {
    let now = crate::now();
    let mut held = Vec::new();
    for e in state::all().into_iter().filter(|e| e.session == session && !e.reported) {
        let Some(lock) = try_lock_file(&lock_path(&e)) else {
            continue;
        };
        let Some(mut e) = state::load(&e.host, &e.name) else {
            continue;
        };
        if e.reported || e.session != session {
            continue;
        }
        e.last_armed = now;
        e.watcher_pid = Some(std::process::id());
        let _ = state::save(&e);
        held.push((e, lock));
    }
    held
}

/// Watch `held` until there's something to say; prints it and returns 2.
/// Returns 0 without a message when every job it held was removed or
/// replaced by a new run (`rm`, then `start` under the same name).
fn finish(held: Vec<(Entry, File)>) -> i32 {
    let armed = crate::now();
    let result = watch(&held, armed, AGAIN_HOOK);
    stamp(&held);
    match result {
        Ok(Some(msg)) => eprintln!("{msg}"),
        Ok(None) => return 0,
        Err(e) => eprintln!(
            "rjob watcher stopped on an error: {e}\nJobs it was watching: {}\nThe Stop hook at the end of this turn arms a new watcher; rjob status shows their state.",
            labels(&held)
        ),
    }
    2
}

/// Still holding the locks: stamp the jobs that run on, so a new session doesn't
/// take them over while this one is busy with the wake-up turn.
fn stamp(held: &[(Entry, File)]) {
    for (e, _) in held {
        if let Some(mut cur) = state::load_run(&e.host, &e.name, &e.run).filter(|c| !c.reported) {
            cur.last_armed = crate::now();
            cur.watcher_pid = None;
            let _ = state::save(&cur);
        }
    }
}

/// `rjob _watch <session>`: the watcher for an OpenCode session. There is no turn
/// end to re-arm it, so it goes on until none of the jobs it can lock is left.
pub fn detached(session: &str) -> i32 {
    // Before taking a job: its lock promises that the session can be woken.
    if !agent::reachable(session) {
        return 1;
    }
    let mut misses = 0;
    loop {
        let held = grab(session);
        if held.is_empty() {
            // `status` probes a lock by taking it for a moment, so look again.
            misses += 1;
            if misses > 3 || !pending(session) {
                return 0;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
            continue;
        }
        misses = 0;
        let msg = match watch(&held, crate::now(), AGAIN_DETACHED) {
            Ok(None) => continue,
            Ok(Some(msg)) => msg,
            Err(e) => format!(
                "rjob watcher stopped on an error: {e}\nNot watched any more: {}. The next rjob call in this session watches them again.",
                labels(&held)
            ),
        };
        if !deliver(session, &msg) {
            // Nobody has heard: leave the ended jobs for whoever looks next.
            for (e, _) in &held {
                update(&e.host, &e.name, &e.run, |c| c.reported = false);
            }
            stamp(&held);
            return 1;
        }
        stamp(&held);
    }
}

/// Post to the session, waiting out a server that is down for a while.
fn deliver(session: &str, msg: &str) -> bool {
    let t0 = crate::now();
    loop {
        match agent::post(session, msg) {
            agent::Sent::Ok => return true,
            agent::Sent::NoSession => return false,
            agent::Sent::Failed if crate::now() - t0 >= DELIVER_FOR => return false,
            agent::Sent::Failed => std::thread::sleep(std::time::Duration::from_secs(STANDBY_POLL)),
        }
    }
}

fn labels(held: &[(Entry, File)]) -> String {
    held.iter().map(|(e, _)| format!("{}/{}", e.host, e.name)).collect::<Vec<_>>().join(", ")
}

/// `rjob _arm`. Returns the process exit code: 0 nothing to watch, 2 wake with `stderr`.
pub fn arm() -> i32 {
    // A crash must wake the session too: a panic would exit 101, which asyncRewake ignores.
    std::panic::set_hook(Box::new(|info| {
        eprintln!(
            "rjob watcher crashed: {info}\nIts jobs keep running on the hosts. The Stop hook at the end of this turn arms a new watcher; rjob status shows their state."
        );
        std::process::exit(2);
    }));
    let input = match read_hook_input() {
        Ok(i) => i,
        Err(e) => {
            eprintln!("rjob _arm: {e}");
            return 1; // non-blocking hook error: shown, and the next turn end tries again
        }
    };
    let held = grab(&input.session);
    if !held.is_empty() {
        return finish(held);
    }
    standby(&input.session)
}

fn pending(session: &str) -> bool {
    state::all().iter().any(|e| e.session == session && !e.reported)
}

/// All of the session's jobs are watched: stay around (one standby per session)
/// and take over any job whose watcher dies while the session is idle.
fn standby(session: &str) -> i32 {
    if !pending(session) {
        return 0;
    }
    let path = state::registry_dir().join(format!(".standby-{session}.lock"));
    let Some(_lock) = try_lock_file(&path) else {
        return 0;
    };
    let t0 = crate::now();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(STANDBY_POLL));
        if !pending(session) {
            let _ = std::fs::remove_file(&path); // still holding it: nobody else uses this file
            return 0;
        }
        if crate::now() - t0 >= DEADLINE {
            return 0;
        }
        let held = grab(session);
        if !held.is_empty() {
            return finish(held);
        }
    }
}

/// One running job as seen in a poll.
struct Live {
    host: String,
    run: String,
    remote: Remote,
    host_now: i64,
}

/// Update this run's record; a record that was removed or belongs to a new run is left alone.
fn update(host: &str, name: &str, run: &str, f: impl FnOnce(&mut Entry)) {
    if let Some(mut e) = state::load_run(host, name, run) {
        f(&mut e);
        let _ = state::save(&e);
    }
}

fn watch(held: &[(Entry, File)], armed: i64, again: &str) -> Result<Option<String>, String> {
    let mut unreachable: BTreeMap<String, (i64, bool)> = BTreeMap::new();
    loop {
        let now = crate::now();
        // Still ours: the record is this run's and not reported yet.
        let mine: Vec<&Entry> = held
            .iter()
            .map(|(e, _)| e)
            .filter(|e| state::load_run(&e.host, &e.name, &e.run).is_some_and(|c| !c.reported))
            .collect();
        if mine.is_empty() {
            return Ok(None);
        }
        let hosts: BTreeSet<&str> = mine.iter().map(|e| e.host.as_str()).collect();
        let mut ended: Vec<String> = Vec::new();
        let mut live: Vec<Live> = Vec::new();
        let mut waiting: Vec<String> = Vec::new(); // running but not seen this poll
        for h in &hosts {
            let here: Vec<&Entry> = mine.iter().copied().filter(|e| e.host == *h).collect();
            let names: Vec<&str> = here.iter().map(|e| e.name.as_str()).collect();
            match crate::query(h, &names) {
                Ok((jobs, host_now)) => {
                    if let Some((_, true)) = unreachable.remove(*h) {
                        for e in &here {
                            update(&e.host, &e.name, &e.run, |c| c.unreachable_noted = false);
                        }
                    }
                    for e in &here {
                        let n = e.name.as_str();
                        match jobs.iter().find(|r| r.name == n) {
                            // A new run under this name on the host: ours is gone, nothing to report.
                            Some(r) if r.run != e.run => {}
                            Some(r) if state::classify(r) == State::Running => live.push(Live {
                                host: h.to_string(),
                                run: e.run.clone(),
                                remote: r.clone(),
                                host_now,
                            }),
                            Some(r) => {
                                ended.push(format!(
                                    "{}{}\n  full output: rjob log {h} {n}",
                                    crate::line(h, r, host_now),
                                    last_lines(h, n, 8)
                                ));
                                update(h, n, &e.run, |c| {
                                    c.reported = true;
                                    c.watcher_pid = None;
                                });
                            }
                            // A start may still be creating it (parallel tool calls): give it 2 min.
                            None if now - e.started < 120 => waiting.push(format!("{h}/{n}")),
                            None => {
                                ended.push(format!(
                                    "{h}/{n}: NOT STARTED: the host has no state for it (a start that failed?). Its record here is removed."
                                ));
                                state::remove_run(h, n, &e.run);
                            }
                        }
                    }
                }
                Err(_) => {
                    let noted = here.iter().any(|e| {
                        state::load_run(&e.host, &e.name, &e.run).is_some_and(|c| c.unreachable_noted)
                    });
                    unreachable.entry(h.to_string()).or_insert((now, noted));
                    waiting.extend(names.iter().map(|n| format!("{h}/{n}")));
                }
            }
        }

        // Stalls and check-ins of the jobs that run, from their current schedules
        // (re-read every poll, so `rjob check` takes effect at once).
        let mut stalled: Vec<(String, i64)> = Vec::new();
        let mut checkin = false;
        for l in &live {
            let Some(e) = state::load_run(&l.host, &l.remote.name, &l.run) else {
                continue;
            };
            let sched =
                state::load_sched(&l.host, &l.remote.name).unwrap_or_else(|| Sched::default_at(e.started));
            if let Some(since) = state::stall_due(&l.remote, l.host_now, &sched, e.stall_noted) {
                stalled.push((format!("{}/{}", l.host, l.remote.name), since));
            }
            if sched.next_checkin(e.last_checkin).is_some_and(|t| now >= t) {
                checkin = true;
            }
        }

        let items = ended.len() + stalled.len() + usize::from(checkin);
        match verdict(now, armed, items, &unreachable) {
            Verdict::Wake => {
                return Ok(Some(wake_message(&ended, &stalled, checkin, &live, &waiting, now, again)));
            }
            Verdict::Unreachable(hs) => {
                for e in mine.iter().filter(|e| hs.contains(&e.host)) {
                    update(&e.host, &e.name, &e.run, |c| c.unreachable_noted = true);
                }
                return Ok(Some(format!(
                    "rjob: cannot reach {} for {} min; its jobs keep running there unless the host is down: {}\nThey are {again}; you'll hear when they end or when the host is back.",
                    hs.join(", "),
                    UNREACHABLE_WAKE / 60,
                    waiting.join(", ")
                )));
            }
            Verdict::Deadline => {
                let all: Vec<String> =
                    live.iter().map(|l| format!("{}/{}", l.host, l.remote.name)).chain(waiting).collect();
                return Ok(Some(format!(
                    "rjob: STILL RUNNING after {}h, {again}: {}",
                    DEADLINE / 3600,
                    all.join(", ")
                )));
            }
            Verdict::Wait => std::thread::sleep(std::time::Duration::from_secs(interval(now, armed))),
        }
    }
}

/// One message for everything this poll found. Every running job is shown
/// with its progress, and the wake counts as its check-in.
fn wake_message(
    ended: &[String],
    stalled: &[(String, i64)],
    checkin: bool,
    live: &[Live],
    waiting: &[String],
    now: i64,
    again: &str,
) -> String {
    let mut head = Vec::new();
    if !ended.is_empty() {
        head.push(format!("{} job{} ended", ended.len(), if ended.len() == 1 { "" } else { "s" }));
    }
    if !stalled.is_empty() {
        head.push(format!("{} stalled", stalled.len()));
    }
    if checkin {
        head.push("check-in".into());
    }
    let mut out = format!("rjob: {}", head.join(", "));
    for e in ended {
        out.push('\n');
        out.push_str(e);
    }
    for l in live {
        let label = format!("{}/{}", l.host, l.remote.name);
        let stall = stalled.iter().find(|(s, _)| *s == label).map(|(_, since)| *since);
        let tag = match stall {
            Some(since) => format!("STALLED, no progress for {}: ", state::duration(l.host_now - since)),
            None => "CHECK-IN: ".to_string(),
        };
        // Record the check-in first, so the line below shows the next one.
        update(&l.host, &l.remote.name, &l.run, |e| {
            e.last_checkin = Some(now);
            if stall.is_some() {
                e.stall_noted = stall;
            }
        });
        out.push_str(&format!(
            "\n{tag}{}{}",
            crate::line(&l.host, &l.remote, l.host_now),
            last_lines(&l.host, &l.remote.name, 5)
        ));
    }
    if !waiting.is_empty() {
        out.push_str(&format!(
            "\nnot seen this poll (host unreachable or just started): {}",
            waiting.join(", ")
        ));
    }
    if !live.is_empty() {
        out.push_str(&format!(
            "\nStill running, {again}. Change check-ins or the stall alert without touching the job: rjob check <host> <name> [--every 2h] [--next 10min] [--stall 30min|off] [--check none]",
        ));
    }
    out
}

/// `rjob _session-start` (synchronous SessionStart hook): what this session
/// should know about jobs, printed as context. Adopts jobs of sessions that are
/// gone; the first `Stop` of this session then watches them.
pub fn session_start() -> i32 {
    let Ok(input) = read_hook_input() else {
        return 0;
    };
    let now = crate::now();
    let mut lines: Vec<String> = Vec::new();
    for e in state::all().into_iter().filter(|e| !e.reported && !e.session.is_empty()) {
        let label = format!("{}/{}", e.host, e.name);
        let then = e
            .then
            .as_deref()
            .filter(|t| !t.is_empty())
            .map(|t| format!(" Planned next step: {t}"))
            .unwrap_or_default();
        if e.session == input.session {
            lines.push(format!(
                "{label} (started by this session) is not reported yet; it is watched again from the end of this turn.{then}"
            ));
            continue;
        }
        // Adopt only under the job's lock, so no watcher writes the record meanwhile.
        let adopted = (now - e.last_armed.max(e.started) >= ADOPT_AFTER)
            .then(|| try_lock_file(&lock_path(&e)))
            .flatten()
            .and_then(|_lock| {
                let mut cur = state::load(&e.host, &e.name)?;
                let old = cur.session.chars().take(8).collect::<String>();
                cur.session = input.session.clone();
                state::save(&cur).ok()?;
                Some(old)
            });
        match adopted {
            Some(old) => lines.push(format!(
                "{label} was started by session {old}…, which is gone; this session has taken it over and is woken when it ends (watched from the end of this turn).{then}"
            )),
            None => lines.push(format!("{label} runs and is watched by another session.")),
        }
    }
    if !lines.is_empty() {
        println!("rjob jobs (rjob status for their state):\n- {}", lines.join("\n- "));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unr(pairs: &[(&str, i64, bool)]) -> BTreeMap<String, (i64, bool)> {
        pairs.iter().map(|(h, s, n)| (h.to_string(), (*s, *n))).collect()
    }

    #[test]
    fn something_to_tell_wakes_first() {
        assert_eq!(verdict(1000, 0, 1, &unr(&[("gpu1", 0, false)])), Verdict::Wake);
    }

    #[test]
    fn unreachable_wakes_once_after_ten_minutes() {
        assert_eq!(verdict(599, 0, 0, &unr(&[("gpu1", 0, false)])), Verdict::Wait);
        assert_eq!(
            verdict(600, 0, 0, &unr(&[("gpu1", 0, false)])),
            Verdict::Unreachable(vec!["gpu1".into()])
        );
        // Already reported: no second wake for the same outage.
        assert_eq!(verdict(5000, 0, 0, &unr(&[("gpu1", 0, true)])), Verdict::Wait);
    }

    #[test]
    fn deadline_before_hook_timeout() {
        const { assert!(DEADLINE < 86400 - 300) };
        assert_eq!(verdict(DEADLINE - 1, 0, 0, &unr(&[])), Verdict::Wait);
        assert_eq!(verdict(DEADLINE, 0, 0, &unr(&[])), Verdict::Deadline);
    }

    #[test]
    fn polling_interval() {
        assert_eq!(interval(100, 0), 15);
        assert_eq!(interval(120, 0), 30);
    }
}
