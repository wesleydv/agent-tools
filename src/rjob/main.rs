//! rjob: long jobs on remote hosts as named systemd units.
//!
//! Nothing is installed on a host: rjob needs ssh, systemd and passwordless sudo there.
//! What it does and how agents are woken: README, rjob.

mod agent;
mod guard;
mod hosts;
mod remote;
mod state;
mod watch;

use agent::Agent;
use clap::{Parser, Subcommand};
use remote::StartSpec;
use state::{Entry, Remote, State};
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "rjob", version, about = "Long jobs on remote hosts as named systemd units")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start a job; returns once the unit runs.
    Start {
        host: String,
        name: String,
        /// Working directory on the host (default: home).
        #[arg(long)]
        cwd: Option<String>,
        /// Memory cap, e.g. 40G (MemoryMax, no swap).
        #[arg(long)]
        mem: Option<String>,
        /// Runtime cap, e.g. 5h or 90min (RuntimeMaxSec).
        #[arg(long)]
        max: Option<String>,
        /// Run as root instead of the ssh user.
        #[arg(long)]
        root: bool,
        /// The next step once the job ends; shown with its result.
        #[arg(long)]
        then: Option<String>,
        /// A local script to copy over and run with bash; the words after -- are its arguments.
        #[arg(long)]
        script: Option<String>,
        /// A SOPS-encrypted env file (repeatable): decrypted on this machine, its
        /// variables reach the job as systemd credentials, never in argv or on disk.
        #[arg(long)]
        env_file: Vec<String>,
        /// Only these variables of --env-file (repeatable).
        #[arg(long)]
        env_key: Vec<String>,
        /// A file or directory on the host whose growth counts as progress (repeatable).
        #[arg(long)]
        progress: Vec<String>,
        /// Check-in wake-ups while it runs: FIRST,EVERY (e.g. 5min,1h), one SPAN, or none.
        #[arg(long, default_value = "5min,1h")]
        check: String,
        /// Wake when there's been no progress this long (e.g. 30min), or off.
        #[arg(long, default_value = "5min")]
        stall: String,
        /// The command (after --).
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// Change a running job's check-ins or stall alert; the job itself is untouched.
    Check {
        host: String,
        name: String,
        /// The whole schedule anew: FIRST,EVERY, one SPAN, or none.
        #[arg(long)]
        check: Option<String>,
        /// Check in every this long from now on.
        #[arg(long)]
        every: Option<String>,
        /// The next check-in this long from now (then every --every).
        #[arg(long)]
        next: Option<String>,
        /// Stall alert after this long without progress, or off.
        #[arg(long)]
        stall: Option<String>,
    },
    /// Show jobs: all hosts, one host, or one job.
    Status { host: Option<String>, name: Option<String> },
    /// Show the end of a job's output.
    Log {
        host: String,
        name: String,
        #[arg(short = 'n', default_value_t = 40)]
        lines: u32,
    },
    /// Stop a job (its whole cgroup) and show how it ended.
    Stop { host: String, name: String },
    /// Forget a job that has ended: its state dir on the host and the record here.
    Rm { host: String, name: String },
    /// Wait in the foreground (at most 9 min) until a check command succeeds on a host.
    Until {
        host: String,
        /// Seconds between checks, e.g. 10s.
        #[arg(long, default_value = "10s")]
        every: String,
        /// Give up after this long, e.g. 5min (at most 9min: under the Bash tool's 10-min timeout).
        #[arg(long, default_value = "5min")]
        max: String,
        /// The check (after --); exit 0 means the condition is met.
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Hook: watch this session's unwatched jobs; exit 2 wakes the session (asyncRewake).
    #[command(name = "_arm", hide = true)]
    Arm,
    /// Detached watcher of an OpenCode session's jobs; started by rjob itself.
    #[command(name = "_watch", hide = true)]
    Watch { session: String },
    /// Hook (SessionStart): report jobs and adopt those of sessions that are gone.
    #[command(name = "_session-start", hide = true)]
    SessionStart,
    /// Hook (PreToolUse): deny hand-rolled job control over ssh.
    #[command(name = "_guard", hide = true)]
    Guard,
}

fn main() -> ExitCode {
    let cmd = Cli::parse().cmd;
    let internal = matches!(cmd, Cmd::Arm | Cmd::Watch { .. } | Cmd::SessionStart | Cmd::Guard);
    let result = run(cmd);
    if !internal {
        agent::rearm();
    }
    match result {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("rjob: {msg}");
            ExitCode::FAILURE
        }
    }
}

type Res = Result<ExitCode, String>;

fn check_host(host: &str) -> Result<(), String> {
    let hosts = hosts::allowed()?;
    if hosts.iter().any(|h| h == host) {
        Ok(())
    } else {
        Err(format!("host {host:?} is not in rjob.toml; rjob runs jobs on {}", hosts.join(", ")))
    }
}

fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 40
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok { Ok(()) } else { Err(format!("job name {name:?} must be kebab-case, at most 40 characters")) }
}

/// systemd sizes: digits with an optional K/M/G/T suffix.
fn check_mem(v: &str) -> Result<(), String> {
    let digits = v.trim_end_matches(['K', 'M', 'G', 'T']);
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) && v.len() - digits.len() <= 1 {
        Ok(())
    } else {
        Err(format!("--mem {v:?}: use e.g. 512M or 40G"))
    }
}

/// systemd time spans as rjob accepts them: digits plus s, min, h or d.
fn check_span(v: &str) -> Result<(), String> {
    let unit_at = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
    if unit_at > 0 && matches!(&v[unit_at..], "s" | "min" | "h" | "d") {
        Ok(())
    } else {
        Err(format!("--max {v:?}: use e.g. 90s, 30min, 5h or 2d"))
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn ssh(host: &str, script: &str) -> Result<remote::Output, String> {
    remote::run(host, script).map_err(|e| format!("cannot run ssh: {e}"))
}

fn run(cmd: Cmd) -> Res {
    match cmd {
        Cmd::Start {
            host,
            name,
            cwd,
            mem,
            max,
            root,
            then,
            script,
            env_file,
            env_key,
            progress,
            check,
            stall,
            argv,
        } => start(StartArgs {
            env_file,
            env_key,
            host,
            name,
            cwd,
            mem,
            max,
            root,
            then,
            script,
            progress,
            check,
            stall,
            argv,
        }),
        Cmd::Check { host, name, check, every, next, stall } => {
            set_check(host, name, check, every, next, stall)
        }
        Cmd::Status { host, name } => status(host, name),
        Cmd::Until { host, every, max, argv } => until(host, every, max, argv),
        Cmd::Arm => Ok(ExitCode::from(watch::arm() as u8)),
        Cmd::Watch { session } => Ok(ExitCode::from(watch::detached(&session) as u8)),
        Cmd::SessionStart => Ok(ExitCode::from(watch::session_start() as u8)),
        Cmd::Guard => Ok(ExitCode::from(guard::hook() as u8)),
        Cmd::Log { host, name, lines } => {
            check_host(&host)?;
            check_name(&name)?;
            let out = ssh(&host, &remote::log_script(&name, lines))?;
            print!("{}", out.stdout);
            eprint!("{}", out.stderr);
            Ok(if out.code == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
        Cmd::Stop { host, name } => {
            check_host(&host)?;
            check_name(&name)?;
            let out = ssh(&host, &remote::stop_script(&name))?;
            eprint!("{}", out.stderr);
            if out.code != 0 {
                return Ok(ExitCode::FAILURE);
            }
            show_one(&host, &name)
        }
        Cmd::Rm { host, name } => {
            check_host(&host)?;
            check_name(&name)?;
            let out = ssh(&host, &remote::rm_script(&name))?;
            eprint!("{}", out.stderr);
            if out.code != 0 {
                return Ok(ExitCode::FAILURE);
            }
            state::remove(&host, &name);
            let _ = std::fs::remove_file(state::sched_path(&host, &name));
            // The lock file stays: a watcher of the old run may still hold it, and a
            // new file under the same name would let two watchers lock "one" job.
            println!("rjob: removed {host}/{name}");
            Ok(ExitCode::SUCCESS)
        }
    }
}

struct StartArgs {
    env_file: Vec<String>,
    env_key: Vec<String>,
    host: String,
    name: String,
    cwd: Option<String>,
    mem: Option<String>,
    max: Option<String>,
    root: bool,
    then: Option<String>,
    script: Option<String>,
    progress: Vec<String>,
    check: String,
    stall: String,
    argv: Vec<String>,
}

/// `--check`: `FIRST,EVERY`, one `SPAN` (first = every), or `none`.
fn parse_check(v: &str) -> Result<(Option<i64>, Option<i64>), String> {
    if v == "none" {
        return Ok((None, None));
    }
    let parts: Vec<&str> = v.split(',').collect();
    let secs = |p: &str| {
        span_secs(p).map(|n| n as i64).map_err(|_| format!("--check {v:?}: use e.g. 5min,1h or 2h or none"))
    };
    match parts.as_slice() {
        [one] => Ok((Some(secs(one)?), Some(secs(one)?))),
        [first, every] => Ok((Some(secs(first)?), Some(secs(every)?))),
        _ => Err(format!("--check {v:?}: use e.g. 5min,1h or 2h or none")),
    }
}

/// `--stall`: a span, or `off`.
fn parse_stall(v: &str) -> Result<Option<i64>, String> {
    if v == "off" {
        return Ok(None);
    }
    span_secs(v).map(|n| Some(n as i64)).map_err(|_| format!("--stall {v:?}: use e.g. 5min, 30min or off"))
}

fn set_check(
    host: String,
    name: String,
    check: Option<String>,
    every: Option<String>,
    next: Option<String>,
    stall: Option<String>,
) -> Res {
    check_host(&host)?;
    check_name(&name)?;
    let e = state::load(&host, &name).ok_or(format!("{host}/{name} has no record on this machine"))?;
    if e.reported {
        return Err(format!("{host}/{name} has ended and been reported"));
    }
    if check.is_none() && every.is_none() && next.is_none() && stall.is_none() {
        let s = state::load_sched(&host, &name).unwrap_or_else(|| state::Sched::default_at(e.started));
        println!("{host}/{name}: {}", s.describe(e.last_checkin, now()));
        return Ok(ExitCode::SUCCESS);
    }
    let mut s = state::load_sched(&host, &name).unwrap_or_else(|| state::Sched::default_at(e.started));
    if let Some(c) = &check {
        (s.first, s.every) = parse_check(c)?;
    }
    if let Some(v) = &every {
        s.every = Some(span_secs(v)? as i64);
        if check.is_none() {
            s.first = None; // the next one is a full --every from now
        }
    }
    if let Some(v) = &next {
        s.first = Some(span_secs(v)? as i64);
    }
    if let Some(v) = &stall {
        s.stall = parse_stall(v)?;
    }
    s.set_at = now();
    state::save_sched(&host, &name, &s).map_err(|e| format!("cannot write the schedule: {e}"))?;
    println!(
        "{host}/{name}: {} (the watcher picks it up within a minute)",
        s.describe(e.last_checkin, now())
    );
    Ok(ExitCode::SUCCESS)
}

fn valid_env_name(k: &str) -> bool {
    k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Decrypt SOPS env files on this machine. Errors name files and variables, never values.
fn load_secrets(files: &[String], keys: &[String]) -> Result<Vec<(String, String)>, String> {
    if files.is_empty() {
        return if keys.is_empty() { Ok(vec![]) } else { Err("--env-key needs --env-file".into()) };
    }
    let mut all: Vec<(String, String)> = Vec::new();
    for f in files {
        let out = std::process::Command::new("sops")
            .args(["-d", "--output-type", "dotenv", f])
            .output()
            .map_err(|e| format!("cannot run sops: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "sops could not decrypt {f}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let text =
            String::from_utf8(out.stdout).map_err(|_| format!("{f}: decrypted content is not UTF-8"))?;
        for (k, v) in parse_dotenv(&text).map_err(|e| format!("{f}: {e}"))? {
            all.retain(|(n, _)| *n != k);
            all.push((k, v));
        }
    }
    for k in keys {
        if !all.iter().any(|(n, _)| n == k) {
            return Err(format!("{k} is not in {}", files.join(", ")));
        }
    }
    if !keys.is_empty() {
        all.retain(|(n, _)| keys.contains(n));
    }
    if all.is_empty() {
        return Err(format!("no variables in {}", files.join(", ")));
    }
    Ok(all)
}

/// `NAME=value` lines (sops' dotenv output); `#` comments, blank lines and an
/// `export ` prefix are skipped, one pair of surrounding quotes is removed.
fn parse_dotenv(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut v = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let l = l.strip_prefix("export ").unwrap_or(l);
        let (k, val) = l.split_once('=').ok_or(format!("line {} is not NAME=value", i + 1))?;
        let k = k.trim();
        if !valid_env_name(k) {
            return Err(format!("line {}: not a variable name", i + 1));
        }
        let val = val.trim();
        let val = ['"', '\''].iter().find_map(|q| val.strip_prefix(*q)?.strip_suffix(*q)).unwrap_or(val);
        v.push((k.to_string(), val.to_string()));
    }
    Ok(v)
}

fn start(a: StartArgs) -> Res {
    let StartArgs {
        env_file,
        env_key,
        host,
        name,
        cwd,
        mem,
        max,
        root,
        then,
        script,
        progress,
        check,
        stall,
        argv,
    } = a;
    check_host(&host)?;
    check_name(&name)?;
    if let Some(m) = &mem {
        check_mem(m)?;
    }
    if let Some(m) = &max {
        check_span(m)?;
    }
    let secrets = load_secrets(&env_file, &env_key)?;
    let (first, every) = parse_check(&check)?;
    let sched =
        state::Sched { extra: Default::default(), first, every, stall: parse_stall(&stall)?, set_at: now() };
    let body = match &script {
        Some(path) => Some(std::fs::read(path).map_err(|e| format!("--script {path}: {e}"))?),
        None => None,
    };
    if body.is_none() && argv.is_empty() {
        return Err("nothing to run: give the command after --, or --script <file>".into());
    }
    // The session that gets woken; empty when no agent session starts the job.
    let session = agent::current_session();
    if let Some(e) = state::load(&host, &name) {
        return Err(format!(
            "{host}/{name} is already known (started {}s ago); rjob status {host} {name}, or rjob rm {host} {name}",
            now() - e.started
        ));
    }

    let mut cmd_record = argv.clone();
    if let Some(p) = &script {
        cmd_record.insert(0, format!("<script {p}>"));
    }
    // This run's id: tells it apart from an earlier or later run under the same name.
    let run = format!(
        "{:x}-{:x}",
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()),
        std::process::id()
    );
    let entry = Entry {
        run: run.clone(),
        extra: Default::default(),
        host: host.clone(),
        name: name.clone(),
        session,
        then: then.clone(),
        cmd: cmd_record,
        started: now(),
        reported: false,
        last_armed: now(),
        watcher_pid: None,
        unreachable_noted: false,
        last_checkin: None,
        stall_noted: None,
        env: secrets.iter().map(|(k, _)| k.clone()).collect(),
    };
    // Before ssh: if the connection drops after systemd-run, the job still has a record.
    state::save_sched(&host, &name, &sched).map_err(|e| format!("cannot write the schedule: {e}"))?;
    state::save(&entry)
        .map_err(|e| format!("cannot write {}: {e}", state::entry_path(&host, &name).display()))?;

    let spec = StartSpec {
        name: &name,
        cwd: cwd.as_deref(),
        mem: mem.as_deref(),
        max: max.as_deref(),
        root,
        then: then.as_deref(),
        script: body.as_deref(),
        argv: &argv,
        progress: &progress,
        secrets: &secrets,
        run: &run,
    };
    let out = ssh(&host, &remote::start_script(&spec))?;
    eprint!("{}", out.stderr);
    let started = out.code == 0 && out.stdout.lines().any(|l| l == remote::STARTED);
    if started {
        let started = format!("rjob: started {host}/{name} (unit rjob-{name})");
        if agent::arm(&entry) {
            println!("{started}; you're woken when it ends. {}", sched.describe(None, sched.set_at));
        } else {
            let why = match agent::of(&entry.session) {
                Agent::Nobody => "no agent session started it",
                _ => "no watcher could reach this session",
            };
            println!("{started}. NOBODY IS WOKEN when it ends ({why}): check with rjob status {host} {name}");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let refused =
        [remote::REFUSED_RUNNING, remote::REFUSED_EXISTS, remote::REFUSED_NO_CWD].contains(&out.code);
    if refused || (out.code != 255 && out.code != 0) {
        // The script stopped before systemd-run or cleaned up after it failed: nothing runs.
        state::remove(&host, &name);
        let _ = std::fs::remove_file(state::sched_path(&host, &name));
        eprintln!("rjob: {host}/{name} not started");
    } else {
        // ssh failed (255) or the script ended without its last line: the unit may run.
        eprintln!(
            "rjob: {host}/{name}: start state unknown (ssh exit {}); the record is kept, check with rjob status {host} {name}",
            out.code
        );
    }
    Ok(ExitCode::FAILURE)
}

/// Seconds of a span rjob accepts (see check_span).
fn span_secs(v: &str) -> Result<u64, String> {
    check_span(v)?;
    let at = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
    let n: u64 = v[..at].parse().map_err(|_| format!("{v:?} is too large"))?;
    Ok(n * match &v[at..] {
        "s" => 1,
        "min" => 60,
        "h" => 3600,
        _ => 86400,
    })
}

fn until(host: String, every: String, max: String, argv: Vec<String>) -> Res {
    check_host(&host)?;
    let every = span_secs(&every)?.max(2);
    let max = span_secs(&max)?;
    if max > 540 {
        return Err(format!(
            "--max {max}s is over 9min; for a longer wait make it a job: rjob start {host} wait-<what> --max <span> -- sh -c 'until <check>; do sleep 10; done'"
        ));
    }
    let out = ssh(&host, &remote::until_script(&argv, every, max))?;
    let mut lines = out.stdout.lines();
    let head: Vec<&str> = lines.next().unwrap_or("").split_whitespace().collect();
    let tail: Vec<&str> = lines.collect();
    let show = |l: &[&str]| {
        if !l.is_empty() {
            println!("  last check output:\n    {}", l.join("\n    "));
        }
    };
    match head.as_slice() {
        ["met", secs, n] => {
            println!(
                "rjob until {host}: MET after {} ({n} check{})",
                state::duration(secs.parse().unwrap_or(0)),
                if *n == "1" { "" } else { "s" }
            );
            show(&tail);
            Ok(ExitCode::SUCCESS)
        }
        ["notmet", secs, n, rc] => {
            println!(
                "rjob until {host}: NOT MET after {} ({n} checks, last exit {rc})",
                state::duration(secs.parse().unwrap_or(0))
            );
            show(&tail);
            Ok(ExitCode::FAILURE)
        }
        _ => Err(format!("{host}: no result from the wait (ssh exit {}): {}", out.code, out.stderr.trim())),
    }
}

/// Query hosts; returns (host, jobs, host time) or the host's error.
fn query(host: &str, names: &[&str]) -> Result<(Vec<Remote>, i64), String> {
    let out = ssh(host, &remote::status_script(names))?;
    if out.code != 0 {
        return Err(format!("ssh exit {}: {}", out.code, out.stderr.trim()));
    }
    let jobs = out.stdout.lines().filter_map(Remote::parse).collect();
    let host_now =
        out.stdout.lines().find_map(|l| l.strip_prefix("now|")).and_then(|s| s.trim().parse().ok());
    Ok((jobs, host_now.unwrap_or_else(now)))
}

fn line(host: &str, r: &Remote, host_now: i64) -> String {
    let s = state::classify(r);
    let took = match (&s, r.end_at) {
        (State::Running, _) => format!("for {}", state::duration(host_now - r.started)),
        (_, Some(end)) => {
            format!("after {}, {} ago", state::duration(end - r.started), state::duration(host_now - end))
        }
        _ => format!("(started {} ago)", state::duration(host_now - r.started)),
    };
    let mut l = format!("{host}/{}: {} {took}", r.name, state::describe(&s));
    let entry = state::load(host, &r.name);
    if s == State::Running {
        match &entry {
            Some(e) if watch::watched(e) => l.push_str(&format!(
                " [watched for session {}]",
                e.session.chars().take(8).collect::<String>()
            )),
            Some(e) => l.push_str(&match agent::of(&e.session) {
                Agent::Nobody => " [no session owns it: nobody is woken]".to_string(),
                a => format!(
                    " [NOT WATCHED now; session {} arms a watcher at its next {}]",
                    e.session.chars().take(8).collect::<String>(),
                    if a == Agent::Claude { "turn end" } else { "rjob call" }
                ),
            }),
            None => l.push_str(" [no record on this machine: nobody is woken]"),
        }
    }
    if s == State::Running {
        l.push('\n');
        l.push_str(&state::progress(r, host_now));
        if let Some(e) = entry.as_ref().filter(|e| !e.env.is_empty()) {
            l.push_str(&format!("\n  env from credentials: {}", e.env.join(", ")));
        }
        if let Some(e) = &entry {
            let sched =
                state::load_sched(host, &r.name).unwrap_or_else(|| state::Sched::default_at(e.started));
            l.push_str(&format!("\n  {}", sched.describe(e.last_checkin, now())));
        }
    }
    if let Some(t) = entry.and_then(|e| e.then).filter(|t| !t.is_empty()) {
        l.push_str(&format!("\n  next step: {t}"));
    }
    l
}

fn show_one(host: &str, name: &str) -> Res {
    let (jobs, host_now) = query(host, &[name])?;
    match jobs.first() {
        Some(r) => {
            println!("{}", line(host, r, host_now));
            Ok(ExitCode::SUCCESS)
        }
        None => Err(format!("no job {name} on {host}")),
    }
}

fn status(host: Option<String>, name: Option<String>) -> Res {
    if let Some(n) = &name {
        check_name(n)?;
    }
    let hosts: Vec<String> = match host {
        Some(h) => {
            check_host(&h)?;
            vec![h]
        }
        None => hosts::allowed()?,
    };
    let names: Vec<&str> = name.as_deref().into_iter().collect();
    let mut any = false;
    for h in &hosts {
        match query(h, &names) {
            Ok((jobs, host_now)) => {
                for r in &jobs {
                    any = true;
                    println!("{}", line(h, r, host_now));
                }
                // Known here but not on the host: a start that never got there.
                for e in state::all().iter().filter(|e| &e.host == h) {
                    if !jobs.iter().any(|r| r.name == e.name) && names.iter().all(|n| *n == e.name) {
                        any = true;
                        println!(
                            "{h}/{}: NOT ON HOST (recorded here {} ago; rjob rm {h} {})",
                            e.name,
                            state::duration(now() - e.started),
                            e.name
                        );
                    }
                }
            }
            Err(e) => {
                any = true;
                println!("{h}: UNREACHABLE ({e})");
            }
        }
    }
    if !any {
        println!("no jobs");
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(check_name("vid-oom").is_ok());
        assert!(check_name("2nd-run").is_ok());
        for bad in ["", "-x", "Vid", "a b", "a/b", "a.b", "x;rm", &"a".repeat(41)] {
            assert!(check_name(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn limits() {
        for ok in ["512M", "40G", "1000"] {
            assert!(check_mem(ok).is_ok(), "{ok}");
        }
        for bad in ["40GB", "G", "4.5G", "40 G", "-1G"] {
            assert!(check_mem(bad).is_err(), "{bad}");
        }
        for ok in ["90s", "30min", "5h", "2d"] {
            assert!(check_span(ok).is_ok(), "{ok}");
        }
        for bad in ["5", "h", "5m", "1.5h", "5h30min"] {
            assert!(check_span(bad).is_err(), "{bad}");
        }
        assert_eq!(span_secs("90s"), Ok(90));
        assert_eq!(span_secs("5min"), Ok(300));
        assert_eq!(span_secs("2h"), Ok(7200));
        assert_eq!(parse_check("5min,1h"), Ok((Some(300), Some(3600))));
        assert_eq!(parse_check("2h"), Ok((Some(7200), Some(7200))));
        assert_eq!(parse_check("none"), Ok((None, None)));
        assert!(parse_check("5min,1h,2h").is_err());
        assert!(parse_check("soon").is_err());
        assert_eq!(parse_stall("off"), Ok(None));
        assert_eq!(parse_stall("30min"), Ok(Some(1800)));
        assert!(parse_stall("5").is_err());
    }

    #[test]
    fn dotenv() {
        let v = parse_dotenv("# c\nA=1\n\nexport B=\"two words\"\nC='x=y'\nD=\n").unwrap();
        let want = [("A", "1"), ("B", "two words"), ("C", "x=y"), ("D", "")];
        assert_eq!(v, want.map(|(a, b)| (a.to_string(), b.to_string())));
        // Errors never contain the line itself (it may hold a value).
        let e = parse_dotenv("A=1\nsecretvalue\n").unwrap_err();
        assert!(!e.contains("secretvalue"), "{e}");
        let e = parse_dotenv("9X=secretvalue\n").unwrap_err();
        assert!(!e.contains("secretvalue"), "{e}");
    }
}
