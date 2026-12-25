//! End-to-end: the real `rjob` binary with a throwaway home, and a fake `ssh` and
//! `opencode` on the PATH. The host side (systemd) is only as real as the fake's answers.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_rjob");
const CLAUDE: &str = "00000000-1111-4222-8333-444444444444";
const OPENCODE: &str = "ses_test";

/// Answers the scripts rjob sends: a start succeeds and leaves its run id, a status reports
/// job `j` in the state that `$FAKE/state` holds, a log prints one line.
const SSH: &str = r#"#!/bin/sh
script=$(cat)
case "$script" in
*systemd-run*)
  printf '%s\n' "$script" | sed -n "s/^printf '%s' '\(.*\)' > \"\$d\/run\"$/\1/p" > "$FAKE/run"
  echo rjob-started ;;
*now\"\|*)
  now=$(date +%s)
  if [ "$(cat "$FAKE/state")" = running ]; then a=active; e=; else a=inactive; e="exit-code exited 4"; fi
  [ -f "$FAKE/run" ] && echo "job|j|$a|$now|b|b|$e|$now|0|3|$now|0||||$(cat "$FAKE/run")|last"
  echo "now|$now" ;;
*tail*) echo "the last output" ;;
esac
"#;

/// Knows one session, and writes down what is posted to it.
const OPENCODE_CLI: &str = r#"#!/bin/sh
case "$3" in
/api/session/ses_test) echo '{}' ;;
/api/session/ses_test/synthetic) printf '%s\n' "$5" >> "$FAKE/posted" ;;
*) echo '{"_tag":"SessionNotFoundError"}'; exit 1 ;;
esac
"#;

struct Env {
    _tmp: TempDir,
    dir: PathBuf,
}

impl Env {
    fn new(state: &str) -> Env {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        for d in ["bin", "home", "config/agent-tools"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        for (name, text) in [("ssh", SSH), ("opencode", OPENCODE_CLI)] {
            let p = dir.join("bin").join(name);
            fs::write(&p, text).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(dir.join("config/agent-tools/rjob.toml"), "hosts = [\"gpu1\"]\n").unwrap();
        fs::write(dir.join("state"), state).unwrap();
        Env { _tmp: tmp, dir }
    }

    /// Run rjob as called from the given session variables, with `stdin` as hook input.
    fn run(&self, session: &[(&str, &str)], args: &[&str], stdin: &str) -> Output {
        let path = format!("{}:{}", self.dir.join("bin").display(), std::env::var("PATH").unwrap());
        let mut child = Command::new(BIN)
            .args(args)
            .env("HOME", self.dir.join("home"))
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("PATH", path)
            .env("FAKE", &self.dir)
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("OPENCODE_SESSION_ID")
            .envs(session.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that doesn't read its stdin may have closed it already.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn start(&self, session: &[(&str, &str)]) -> String {
        let o = self.run(session, &["start", "gpu1", "j", "--then", "compare", "--", "true"], "");
        assert!(o.status.success(), "{}", err(&o));
        out(&o)
    }

    fn record(&self) -> serde_json::Value {
        let p = self.dir.join("home/.rjob/jobs/gpu1-j.json");
        serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap()
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn only_configured_hosts() {
    let e = Env::new("running");
    let o = e.run(&[], &["start", "other", "j", "--", "true"], "");
    assert!(!o.status.success());
    assert!(err(&o).contains("rjob runs jobs on gpu1"), "{}", err(&o));

    fs::remove_file(e.dir.join("config/agent-tools/rjob.toml")).unwrap();
    let o = e.run(&[], &["start", "gpu1", "j", "--", "true"], "");
    assert!(!o.status.success());
    assert!(err(&o).contains("agent-tools/rjob.toml"), "{}", err(&o));
    assert!(!e.dir.join("run").exists(), "a refused start reached the host");
}

#[test]
fn without_a_session_nobody_is_woken_and_it_says_so() {
    let e = Env::new("running");
    assert!(e.start(&[]).contains("NOBODY IS WOKEN"));
    assert!(out(&e.run(&[], &["status"], "")).contains("nobody is woken"));
}

#[test]
fn opencode_session_gets_the_end_posted() {
    let e = Env::new("ended");
    let said = e.start(&[("OPENCODE_SESSION_ID", OPENCODE)]);
    assert!(said.contains("you're woken when it ends"), "{said}");
    let t0 = Instant::now();
    let posted = loop {
        match fs::read_to_string(e.dir.join("posted")) {
            Ok(p) if p.ends_with('\n') => break p,
            _ if t0.elapsed() > Duration::from_secs(20) => panic!("nothing was posted"),
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    let v: serde_json::Value = serde_json::from_str(posted.trim()).unwrap();
    let text = v["text"].as_str().unwrap();
    for want in ["1 job ended", "gpu1/j: FINISHED exit 4", "next step: compare", "the last output"] {
        assert!(text.contains(want), "no {want:?} in {text}");
    }
    assert_eq!(e.record()["reported"], true);
}

#[test]
fn unknown_opencode_session_is_not_promised_a_wake() {
    let e = Env::new("running");
    let said = e.start(&[("OPENCODE_SESSION_ID", "ses_gone")]);
    assert!(said.contains("NOBODY IS WOKEN"), "{said}");
    assert_eq!(e.record()["reported"], false);
}

#[test]
fn claude_hook_wakes_with_exit_2() {
    let e = Env::new("ended");
    let session = [("CLAUDE_CODE_SESSION_ID", CLAUDE), ("OPENCODE_SESSION_ID", OPENCODE)];
    assert!(e.start(&session).contains("you're woken when it ends"));
    let input = format!("{{\"session_id\":\"{CLAUDE}\"}}");
    let o = e.run(&[], &["_arm"], &input);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("gpu1/j: FINISHED exit 4"), "{}", err(&o));
    // Reported once: nothing is left to watch.
    assert_eq!(e.run(&[], &["_arm"], &input).status.code(), Some(0));
    assert!(!e.dir.join("posted").exists());
}

#[test]
fn guard_needs_no_config_and_denies() {
    let e = Env::new("running");
    fs::remove_file(e.dir.join("config/agent-tools/rjob.toml")).unwrap();
    let hook = |cmd: &str| {
        let input = serde_json::json!({ "tool_input": { "command": cmd } }).to_string();
        let o = e.run(&[], &["_guard"], &input);
        assert!(o.status.success());
        out(&o)
    };
    assert!(hook("ssh gpu1 'nohup ./x.sh &'").contains("\"deny\""));
    assert_eq!(hook("ssh gpu1 uptime"), "");
}
