//! What a job's state is, decided from the files and systemd, never from a
//! process pattern.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// One job as the host's status script reports it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Remote {
    pub name: String,
    /// `systemctl is-active`: active, activating, deactivating, inactive, failed…
    pub active: String,
    pub started: i64,
    pub boot_saved: String,
    pub boot_now: String,
    /// ExecStopPost's line: `$SERVICE_RESULT $EXIT_CODE $EXIT_STATUS`.
    pub end: Option<String>,
    pub end_at: Option<i64>,
    pub stopped: bool,
    /// out.log size and mtime.
    pub log_size: u64,
    pub log_at: Option<i64>,
    /// The --progress files: total size, newest mtime.
    pub prog_size: u64,
    pub prog_at: Option<i64>,
    /// systemd's MemoryCurrent and CPUUsageNSec while the unit runs.
    pub mem: Option<u64>,
    pub cpu_ns: Option<u64>,
    /// The run id from `~/.rjob/<name>/run` (empty for older jobs).
    pub run: String,
    /// The last line of out.log, cut to 200 characters.
    pub last_line: String,
}

impl Remote {
    /// `job|name|active|started|boot_saved|boot_now|end|end_mtime|stopped|log_size|log_mtime|prog_size|prog_mtime|mem|cpu_ns|run|last_line`
    pub fn parse(line: &str) -> Option<Remote> {
        let f: Vec<&str> = line.splitn(17, '|').collect();
        if f.len() != 17 || f[0] != "job" {
            return None;
        }
        let opt = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
        let num = |s: &str| s.trim().parse::<i64>().ok();
        let unum = |s: &str| s.trim().parse::<u64>().ok();
        Some(Remote {
            name: f[1].to_string(),
            active: f[2].trim().to_string(),
            started: num(f[3])?,
            boot_saved: f[4].trim().to_string(),
            boot_now: f[5].trim().to_string(),
            end: opt(f[6]),
            end_at: num(f[7]),
            stopped: f[8].trim() == "1",
            log_size: unum(f[9]).unwrap_or(0),
            log_at: num(f[10]),
            prog_size: unum(f[11]).unwrap_or(0),
            prog_at: num(f[12]),
            mem: unum(f[13]),
            cpu_ns: unum(f[14]),
            run: f[15].trim().to_string(),
            last_line: f[16].trim_end().to_string(),
        })
    }

    /// When the job last showed progress: output or a progress file changed,
    /// or it started.
    pub fn last_progress(&self) -> i64 {
        self.started.max(self.log_at.unwrap_or(0)).max(self.prog_at.unwrap_or(0))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    Running,
    /// Exited by itself: 0 or not.
    Finished(i32),
    /// Ended by systemd: `oom-kill`, `timeout`, `signal`, `core-dump`…, with code and status.
    Failed {
        result: String,
        detail: String,
    },
    /// Ended by `rjob stop`.
    Stopped,
    /// No end record and the host has booted since: the job died with it.
    Lost,
    /// No end record, same boot, unit gone. Shouldn't happen; never reported as done.
    Vanished,
}

pub fn classify(r: &Remote) -> State {
    // deactivating: ExecStopPost is still writing the end record.
    if matches!(r.active.as_str(), "active" | "activating" | "deactivating" | "reloading") {
        return State::Running;
    }
    match &r.end {
        Some(end) => {
            if r.stopped {
                return State::Stopped;
            }
            let w: Vec<&str> = end.split_whitespace().collect();
            let (result, code, status) = (
                w.first().copied().unwrap_or(""),
                w.get(1).copied().unwrap_or(""),
                w.get(2).copied().unwrap_or(""),
            );
            match (result, code, status.parse::<i32>()) {
                ("success" | "exit-code", "exited", Ok(n)) => State::Finished(n),
                _ => State::Failed { result: result.to_string(), detail: format!("{code} {status}") },
            }
        }
        None if r.boot_saved != r.boot_now => State::Lost,
        None => State::Vanished,
    }
}

pub fn describe(s: &State) -> String {
    match s {
        State::Running => "RUNNING".into(),
        State::Finished(n) => format!("FINISHED exit {n}"),
        State::Failed { result, detail } => format!("FAILED: {result} ({detail})"),
        State::Stopped => "STOPPED by rjob stop".into(),
        State::Lost => "LOST: the host rebooted while it ran".into(),
        State::Vanished => "VANISHED: unit gone without an end record (check the host)".into(),
    }
}

pub fn duration(secs: i64) -> String {
    let s = secs.max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// This machine's record of a job: who owns it and what comes next. Written by
/// `start` before ssh is opened, so a start whose ssh drops still has one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// This run of the job (a name can be reused after `rm`); the same in
    /// `~/.rjob/<name>/run` on the host. Empty for jobs started before it existed.
    #[serde(default)]
    pub run: String,
    pub host: String,
    pub name: String,
    /// The agent session that started (or adopted) it, see agent.rs; empty: none.
    pub session: String,
    pub then: Option<String>,
    pub cmd: Vec<String>,
    pub started: i64,
    #[serde(default)]
    pub reported: bool,
    /// When the owning session last armed a watcher for it (or one stopped).
    #[serde(default)]
    pub last_armed: i64,
    #[serde(default)]
    pub watcher_pid: Option<u32>,
    /// The current outage of its host has been reported once already.
    #[serde(default)]
    pub unreachable_noted: bool,
    /// When the last check-in woke the session.
    #[serde(default)]
    pub last_checkin: Option<i64>,
    /// The `last_progress` time of the stall already reported (one wake per stall).
    #[serde(default)]
    pub stall_noted: Option<i64>,
    /// Names of the secrets passed as credentials (never their values).
    #[serde(default)]
    pub env: Vec<String>,
    /// Fields this version doesn't know, kept when it rewrites the record (a
    /// watcher started by an older binary must not drop newer fields).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// When to wake the session while a job runs. Its own file, written only by
/// `start` and `rjob check`, so it can change while a watcher holds the job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sched {
    /// First check-in this long after `set_at` (None: one `every`).
    pub first: Option<i64>,
    /// Then every this long (None: no more check-ins).
    pub every: Option<i64>,
    /// Wake when there's been no progress this long (None: off).
    pub stall: Option<i64>,
    /// When this schedule was set.
    pub set_at: i64,
    #[serde(flatten, default)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

pub const DEFAULT_FIRST: i64 = 300;
pub const DEFAULT_EVERY: i64 = 3600;
pub const DEFAULT_STALL: i64 = 300;

impl Sched {
    pub fn default_at(t: i64) -> Sched {
        Sched {
            extra: Default::default(),
            first: Some(DEFAULT_FIRST),
            every: Some(DEFAULT_EVERY),
            stall: Some(DEFAULT_STALL),
            set_at: t,
        }
    }

    /// When the next check-in is due, given the last one.
    pub fn next_checkin(&self, last: Option<i64>) -> Option<i64> {
        match last {
            // A check-in since this schedule was set: count from it.
            Some(l) if l >= self.set_at => self.every.map(|e| l + e),
            _ => self.first.or(self.every).map(|f| self.set_at + f),
        }
    }

    pub fn describe(&self, last: Option<i64>, now: i64) -> String {
        let check = match (self.next_checkin(last), self.every) {
            (None, _) => "no check-ins".to_string(),
            (Some(n), Some(e)) => format!("check-in in {}, then every {}", duration(n - now), duration(e)),
            (Some(n), None) => format!("one check-in in {}", duration(n - now)),
        };
        let stall = match self.stall {
            Some(s) => format!("stall alert after {} without output", duration(s)),
            None => "no stall alert".into(),
        };
        format!("{check}; {stall}")
    }
}

/// The stall to report now, as its `last_progress` time; None when there's none
/// or it was reported already.
pub fn stall_due(r: &Remote, host_now: i64, sched: &Sched, noted: Option<i64>) -> Option<i64> {
    let limit = sched.stall?;
    let since = r.last_progress();
    (host_now - since >= limit && noted != Some(since)).then_some(since)
}

pub fn sched_path(host: &str, name: &str) -> PathBuf {
    registry_dir().join(format!("{host}-{name}.sched.json"))
}

pub fn load_sched(host: &str, name: &str) -> Option<Sched> {
    serde_json::from_str(&std::fs::read_to_string(sched_path(host, name)).ok()?).ok()
}

pub fn save_sched(host: &str, name: &str, s: &Sched) -> std::io::Result<()> {
    std::fs::create_dir_all(registry_dir())?;
    let path = sched_path(host, name);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(s).expect("serialisable"))?;
    std::fs::rename(tmp, path)
}

pub fn bytes(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.1} KB", n as f64 / 1024.0),
        1_048_576..1_073_741_824 => format!("{:.1} MB", n as f64 / 1_048_576.0),
        _ => format!("{:.1} GB", n as f64 / 1_073_741_824.0),
    }
}

/// The progress lines of a running job: resources, output, progress files, last line.
pub fn progress(r: &Remote, host_now: i64) -> String {
    let mut res = Vec::new();
    if let Some(m) = r.mem {
        res.push(format!("mem {}", bytes(m)));
    }
    if let Some(c) = r.cpu_ns {
        res.push(format!("cpu {}", duration((c / 1_000_000_000) as i64)));
    }
    let ago = |t: Option<i64>| t.map_or("never".into(), |t| format!("{} ago", duration(host_now - t)));
    let mut out = format!("  output: {}, last change {}", bytes(r.log_size), ago(r.log_at));
    if r.prog_at.is_some() || r.prog_size > 0 {
        out.push_str(&format!("; progress files: {}, last change {}", bytes(r.prog_size), ago(r.prog_at)));
    }
    if !res.is_empty() {
        out.push_str(&format!(" [{}]", res.join(", ")));
    }
    if !r.last_line.is_empty() {
        out.push_str(&format!("\n  last line: {}", r.last_line));
    }
    out
}

pub fn registry_dir() -> PathBuf {
    let home = std::env::var_os("HOME").expect("HOME is set");
    PathBuf::from(home).join(".rjob/jobs")
}

pub fn entry_path(host: &str, name: &str) -> PathBuf {
    registry_dir().join(format!("{host}-{name}.json"))
}

pub fn load(host: &str, name: &str) -> Option<Entry> {
    let text = std::fs::read_to_string(entry_path(host, name)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save(e: &Entry) -> std::io::Result<()> {
    std::fs::create_dir_all(registry_dir())?;
    let path = entry_path(&e.host, &e.name);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(e).expect("serialisable"))?;
    std::fs::rename(tmp, path)
}

/// The record of this run of the job; None when it was removed or replaced by a new run.
pub fn load_run(host: &str, name: &str, run: &str) -> Option<Entry> {
    load(host, name).filter(|e| e.run == run)
}

/// Remove the record only if it is still this run's.
pub fn remove_run(host: &str, name: &str, run: &str) {
    if load_run(host, name, run).is_some() {
        remove(host, name);
        let _ = std::fs::remove_file(sched_path(host, name));
    }
}

pub fn remove(host: &str, name: &str) {
    let _ = std::fs::remove_file(entry_path(host, name));
}

pub fn all() -> Vec<Entry> {
    let Ok(dir) = std::fs::read_dir(registry_dir()) else {
        return vec![];
    };
    let mut v: Vec<Entry> = dir
        .flatten()
        .filter(|d| d.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|d| serde_json::from_str(&std::fs::read_to_string(d.path()).ok()?).ok())
        .collect();
    v.sort_by_key(|e| e.started);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(active: &str, end: &str, stopped: bool, boot_now: &str) -> Remote {
        Remote {
            name: "t".into(),
            active: active.into(),
            started: 100,
            boot_saved: "b1".into(),
            boot_now: boot_now.into(),
            end: (!end.is_empty()).then(|| end.into()),
            end_at: Some(200),
            stopped,
            ..Default::default()
        }
    }

    #[test]
    fn checkin_schedule() {
        let s = Sched {
            extra: Default::default(),
            first: Some(300),
            every: Some(3600),
            stall: None,
            set_at: 1000,
        };
        assert_eq!(s.next_checkin(None), Some(1300));
        assert_eq!(s.next_checkin(Some(1300)), Some(4900));
        // Changed on the fly at 5000 to every 2h: the next one is 2h after the change.
        let s2 =
            Sched { extra: Default::default(), first: None, every: Some(7200), stall: None, set_at: 5000 };
        assert_eq!(s2.next_checkin(Some(4900)), Some(12200));
        assert_eq!(s2.next_checkin(Some(12200)), Some(19400));
        // `--next 10min` after a change.
        let s3 = Sched {
            extra: Default::default(),
            first: Some(600),
            every: Some(7200),
            stall: None,
            set_at: 5000,
        };
        assert_eq!(s3.next_checkin(Some(4900)), Some(5600));
        let none = Sched { extra: Default::default(), first: None, every: None, stall: None, set_at: 0 };
        assert_eq!(none.next_checkin(None), None);
    }

    #[test]
    fn stall_once_per_episode() {
        let s = Sched { extra: Default::default(), first: None, every: None, stall: Some(300), set_at: 0 };
        let mut r = remote("active", "", false, "b1");
        r.log_at = Some(1000);
        assert_eq!(stall_due(&r, 1299, &s, None), None);
        assert_eq!(stall_due(&r, 1300, &s, None), Some(1000));
        // Reported: no second wake for the same stall.
        assert_eq!(stall_due(&r, 5000, &s, Some(1000)), None);
        // Output resumed, then stopped again: a new stall.
        r.log_at = Some(6000);
        assert_eq!(stall_due(&r, 6300, &s, Some(1000)), Some(6000));
        // A progress file counts as progress too.
        r.prog_at = Some(6200);
        assert_eq!(stall_due(&r, 6300, &s, Some(1000)), None);
        let off = Sched { stall: None, ..s };
        assert_eq!(stall_due(&r, 99999, &off, None), None);
    }

    // The end lines are the ones systemd 255 writes.
    #[test]
    fn classify_probed_end_records() {
        assert_eq!(classify(&remote("inactive", "success exited 0", false, "b1")), State::Finished(0));
        assert_eq!(classify(&remote("inactive", "exit-code exited 3", false, "b1")), State::Finished(3));
        assert!(matches!(classify(&remote("inactive", "timeout killed TERM", false, "b1")),
            State::Failed { result, .. } if result == "timeout"));
        assert!(matches!(classify(&remote("inactive", "oom-kill killed KILL", false, "b1")),
            State::Failed { result, .. } if result == "oom-kill"));
        assert_eq!(classify(&remote("inactive", "success killed TERM", true, "b1")), State::Stopped);
    }

    #[test]
    fn classify_without_end_record() {
        assert_eq!(classify(&remote("active", "", false, "b1")), State::Running);
        assert_eq!(classify(&remote("deactivating", "", false, "b1")), State::Running);
        assert_eq!(classify(&remote("inactive", "", false, "b2")), State::Lost);
        assert_eq!(classify(&remote("inactive", "", false, "b1")), State::Vanished);
        // A stop marker without an end record is not "stopped": something else ended it.
        assert_eq!(classify(&remote("inactive", "", true, "b1")), State::Vanished);
    }

    #[test]
    fn parse_status_line() {
        let r =
            Remote::parse("job|vid|inactive|100|b1|b1|exit-code exited 3|250|0|12|240||||||last").unwrap();
        assert_eq!(r.end.as_deref(), Some("exit-code exited 3"));
        assert_eq!(r.end_at, Some(250));
        assert_eq!((r.log_size, r.log_at, r.last_line.as_str()), (12, Some(240), "last"));
        let r = Remote::parse("job|vid|active|100|b1|b1|||0|0||5|300|1048576|2000000000|r1|a|b").unwrap();
        assert_eq!(r.end, None);
        assert_eq!(
            (r.prog_size, r.prog_at, r.mem, r.cpu_ns),
            (5, Some(300), Some(1048576), Some(2_000_000_000))
        );
        // A last line that contains the separator stays whole.
        assert_eq!(r.last_line, "a|b");
        assert_eq!(r.run, "r1");
        assert!(Remote::parse("now|123").is_none());
        assert!(Remote::parse("job|too|few").is_none());
    }

    #[test]
    fn records_keep_unknown_fields() {
        // A record written by a newer version, rewritten by this one.
        let json = r#"{"host":"gpu1","name":"x","session":"s","then":null,"cmd":[],"started":1,"future_field":[1,2]}"#;
        let e: Entry = serde_json::from_str(json).unwrap();
        assert_eq!(e.run, "");
        let back = serde_json::to_string(&e).unwrap();
        assert!(back.contains(r#""future_field":[1,2]"#), "{back}");
    }

    #[test]
    fn durations() {
        assert_eq!(duration(5), "5s");
        assert_eq!(duration(2832), "47m12s");
        assert_eq!(duration(7260), "2h01m");
    }
}
