//! `rjob _guard`: a PreToolUse hook on Bash and Monitor. It denies the shell
//! patterns that lost or killed remote jobs and names
//! the rjob command to use instead. It only reads the command text, so it
//! costs nothing per call.
//!
//! It is a filter on text, not a shell parser: it errs towards denying
//! anything that looks like hand-rolled job control over ssh. `# rjob-ok:
//! <reason>` in the command lets one through, visibly in the transcript.

use std::io::Read;

/// Decide on one command: None to allow, Some(reason) to deny.
pub fn check(cmd: &str) -> Option<String> {
    if cmd.contains("# rjob-ok:") {
        return None;
    }
    let (text, remote_bodies) = split_heredocs(cmd);
    // A secret in a job's command ends up in ps, the unit, rjob's records and status.
    for seg in segments(&text).iter().filter(|s| is_rjob(s) && has_word(s, "start")) {
        if let Some(what) = secret_in(seg) {
            return Some(format!(
                "{what} with a literal value in `rjob start`: it would show in ps, in the unit and in rjob's records. Pass secrets with `--env-file <sops file> [--env-key NAME]`: they reach the job as environment variables through systemd credentials, never in argv or on disk."
            ));
        }
    }
    // rjob calls are the sanctioned path: their job command (after --) may well loop and sleep.
    let segs: Vec<String> = segments(&text).into_iter().filter(|s| !is_rjob(s)).collect();
    // What runs on a host: each ssh call (with its quoted command) and the heredocs fed to one.
    let mut remote: Vec<String> = segs.iter().filter(|s| command_word(s) == Some("ssh")).cloned().collect();
    remote.extend(remote_bodies);
    if remote.is_empty() {
        return None;
    }
    if let Some(why) = remote.iter().find_map(|r| check_remote(r)) {
        return Some(why);
    }
    // Local waits around ssh: `until ssh …; do sleep 60; done`, `sleep 60; ssh …`.
    let local: Vec<&String> = segs.iter().filter(|s| command_word(s) != Some("ssh")).collect();
    let loop_open = segs.iter().any(|s| matches!(first_word(s), Some("while" | "until" | "for")));
    if loop_open && local.iter().any(|s| command_word(s) == Some("sleep")) {
        return Some(format!("{WAIT} {WAIT_HOW}"));
    }
    for s in local.iter().filter(|s| command_word(s) == Some("sleep")) {
        if let Some(n) = long_sleep(s) {
            return Some(format!("`sleep {n}` around ssh is a hand-rolled wait. {WAIT_HOW}"));
        }
    }
    None
}

/// The rules for text that runs on a host.
fn check_remote(r: &str) -> Option<String> {
    for tool in ["pkill", "pgrep"] {
        for args in after_word(r, tool) {
            if let Some(p) = f_pattern(&args)
                && !p.contains('[')
            {
                return Some(format!(
                    "`{tool} -f {p}` over ssh also matches the remote shell that runs it ({}). Use `rjob status <host> [name]` / `rjob stop <host> <name>` for rjob jobs; for other processes use the bracket trick (`{tool} -f '[{}]{}'`)",
                    if tool == "pkill" {
                        "the ssh session kills itself, exit 255"
                    } else {
                        "it finds its own shell; a wait on it never ends"
                    },
                    p.chars().next().unwrap_or('x'),
                    p.chars().skip(1).collect::<String>()
                ));
            }
        }
    }
    let looped = has_word(r, "while") || has_word(r, "until") || (has_word(r, "for") && r.contains("seq"));
    if looped && has_word(r, "sleep") {
        return Some(format!("{WAIT} {WAIT_HOW}"));
    }
    if let Some(n) = long_sleep(r) {
        return Some(format!("`sleep {n}` over ssh is a hand-rolled wait. {WAIT_HOW}"));
    }
    for w in ["nohup", "setsid", "disown", "systemd-run"] {
        if has_word(r, w) {
            return Some(format!("`{w}` over ssh starts a job nothing tracks. {START_HOW}"));
        }
    }
    let screen =
        after_word(r, "screen").iter().any(|a| a.split_whitespace().take(3).any(|t| t.starts_with("-d")));
    let tmux = after_word(r, "tmux").iter().any(|a| {
        let t: Vec<&str> = a.split_whitespace().take(4).collect();
        t.iter().any(|x| x.starts_with("new")) && t.iter().any(|x| x.starts_with("-d"))
    });
    if screen || tmux {
        return Some(format!(
            "A detached screen/tmux session over ssh has no exit status to watch. {START_HOW}"
        ));
    }
    None
}

/// A secret-looking `NAME=value` (NAME ending in KEY, TOKEN, SECRET, PASSWORD…) or
/// an API-key/bearer header, with a literal value (not `$VAR`).
fn secret_in(text: &str) -> Option<String> {
    let literal = |v: &str| {
        let v = v.trim_start_matches(['"', '\'']);
        !v.is_empty() && !v.starts_with(['$', ' ', '"', '\'']) && !v.starts_with(char::is_whitespace)
    };
    for (i, _) in text.match_indices('=') {
        let name: String = text[..i]
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let last = name.rsplit('_').next().unwrap_or("");
        if matches!(last, "KEY" | "APIKEY" | "TOKEN" | "SECRET" | "PASSWORD" | "PASSWD" | "PASS" | "PAT")
            && literal(&text[i + 1..])
        {
            return Some(format!("`{name}=…`"));
        }
    }
    let lower = text.to_ascii_lowercase();
    for h in ["x-api-key:", "authorization: bearer", "authorization:bearer"] {
        for (i, _) in lower.match_indices(h) {
            if literal(lower[i + h.len()..].trim_start()) {
                return Some(format!("A `{}` header", &h[..h.len() - if h.ends_with(':') { 1 } else { 0 }]));
            }
        }
    }
    None
}

/// The first `sleep` of 30 s or more in `text` (or one whose length isn't a plain number).
fn long_sleep(text: &str) -> Option<String> {
    for args in after_word(text, "sleep") {
        let n = args.split_whitespace().next().unwrap_or("");
        // `sleep 1;` → 1. Anything not a plain number (`$t`, `5m`) counts as long.
        let digits: String = n.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        let rest = n[digits.len()..].trim_start_matches('s');
        let secs: Option<f64> = digits
            .parse()
            .ok()
            .filter(|_| rest.is_empty() || rest.starts_with([';', ')', '\'', '"', '&', '|']));
        if secs.is_none_or(|s| s >= 30.0) {
            return Some(n.trim_end_matches([';', ')', '\'', '"']).to_string());
        }
    }
    None
}

/// The segment's first word, as written.
fn first_word(seg: &str) -> Option<&str> {
    seg.split_whitespace().next()
}

/// The command a segment runs: past VAR=value assignments, `sudo` and shell keywords.
fn command_word(seg: &str) -> Option<&str> {
    seg.split_whitespace().find(|w| {
        let assignment = w.contains('=') && !w.starts_with(['-', '/', '\'', '"']);
        !assignment
            && !matches!(
                *w,
                "sudo" | "do" | "then" | "else" | "elif" | "!" | "while" | "until" | "if" | "time" | "exec"
            )
    })
}

const START_HOW: &str = "Start it with `rjob start <host> <name> [--then \"next step\"] -- <command>`: it runs as a named systemd unit, and this session is woken when it ends.";
const WAIT_HOW: &str = "For a short wait on a condition (at most 9 min): `rjob until <host> [--every 10s] [--max 5min] -- <check>`; it ends saying MET or NOT MET. A job started with `rjob start` is watched already and wakes this session when it ends. A longer wait is a job itself: `rjob start <host> wait-<what> --max 2h -- sh -c 'until <check>; do sleep 30; done'`.";
const WAIT: &str =
    "A hand-rolled wait over ssh (while/until/for … sleep): it can hang, or give up looking like success.";

/// The hook: reads the tool call from stdin, prints a deny decision or nothing.
pub fn hook() -> i32 {
    let mut s = String::new();
    if std::io::stdin().read_to_string(&mut s).is_err() {
        return 0;
    }
    // Never block Bash on our own failure: a broken guard must not stop all work.
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) else {
        return 0;
    };
    let cmd = v["tool_input"]["command"].as_str().unwrap_or("");
    if let Some(reason) = check(cmd) {
        let out = serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": format!("rjob guard: {reason} (Escape hatch, only with a real reason: add `# rjob-ok: <reason>` to the command.)"),
            }
        });
        println!("{out}");
    }
    0
}

/// Heredoc bodies are data (file contents, docs, Python), so they're taken out
/// of the command. A body a shell reads over ssh (`ssh host bash -s <<'EOF'`)
/// runs on the host: it is returned separately, to be checked as remote text.
fn split_heredocs(cmd: &str) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut remote = Vec::new();
    let mut lines = cmd.lines();
    while let Some(line) = lines.next() {
        out.push_str(line);
        out.push('\n');
        let Some(at) = line.find("<<") else { continue };
        let tag: String = line[at + 2..]
            .trim_start_matches(['-', '~'])
            .trim_start()
            .trim_start_matches(['\'', '"'])
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if tag.is_empty() {
            continue;
        }
        let opener = line[..at].trim_end();
        let to_host = has_word(line, "ssh")
            && ["bash", "sh", "-s", "-e", "-ex", "-eu", "-euo pipefail"].iter().any(|w| opener.ends_with(w));
        let mut body = String::new();
        for l in lines.by_ref() {
            // The tag may close an outer quote too: `EOF'` inside `ssh host '…'`.
            if l.trim().trim_end_matches(['\'', '"']) == tag {
                out.push_str(l);
                out.push('\n');
                break;
            }
            body.push_str(l);
            body.push('\n');
        }
        if to_host {
            remote.push(body);
        }
    }
    (out, remote)
}

/// Split on the shell's command separators outside quotes: ; & && || | newline ( ) { }.
fn segments(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut sq, mut dq, mut esc) = (false, false, false);
    let chars: Vec<char> = cmd.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if esc {
            esc = false;
            cur.push(c);
            continue;
        }
        match c {
            '\\' if !sq => {
                esc = true;
                cur.push(c);
            }
            '\'' if !dq => {
                sq = !sq;
                cur.push(c);
            }
            '"' if !sq => {
                dq = !dq;
                cur.push(c);
            }
            // `>&`, `&>` and `2>&1` are redirections, not separators.
            '&' if !sq && !dq && (i > 0 && chars[i - 1] == '>' || chars.get(i + 1) == Some(&'>')) => {
                cur.push(c)
            }
            ';' | '&' | '|' | '\n' | '(' | ')' | '{' | '}' if !sq && !dq => {
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_string());
                }
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// A segment whose command (after VAR=value assignments) is rjob, on the PATH or through a project's bin/rjob.
fn is_rjob(seg: &str) -> bool {
    seg.split_whitespace()
        .find(|w| !(w.contains('=') && !w.starts_with('-') && !w.starts_with('/')))
        .is_some_and(|w| w == "rjob" || w.ends_with("/rjob"))
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-' || c == '.' || c == '/'
}

/// Where `w` occurs as a whole word (inside quotes too): byte offsets just past it.
fn word_ends(text: &str, w: &str) -> Vec<usize> {
    let mut v = Vec::new();
    let mut from = 0;
    while let Some(i) = text[from..].find(w) {
        let start = from + i;
        let end = start + w.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        // `/usr/bin/pkill` counts; `ssh-keygen`, `myssh`, `x.ssh` don't.
        let ok_before = before.is_none_or(|c| !is_word_char(c) || c == '/');
        let ok_after = after.is_none_or(|c| !is_word_char(c));
        if ok_before && ok_after {
            v.push(end);
        }
        from = end;
    }
    v
}

fn has_word(text: &str, w: &str) -> bool {
    !word_ends(text, w).is_empty()
}

/// The rest of the line after each occurrence of `w`.
fn after_word(text: &str, w: &str) -> Vec<String> {
    word_ends(text, w).into_iter().map(|e| text[e..].lines().next().unwrap_or("").to_string()).collect()
}

/// The pattern of a `pkill`/`pgrep` call when it has -f (alone or combined, e.g. -af, -fl).
/// Shell-like words: quotes group (`'python3 [m]oss'` is one word) and are
/// removed; a quote that closes an outer layer (the `"` ending an ssh
/// argument) just ends the word.
fn words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '\\') => {}
            (None, '\'' | '"') if cur.is_empty() => quote = Some(c),
            (None, '\'' | '"') => {}
            (None, c) if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn f_pattern(args: &str) -> Option<String> {
    let mut has_f = false;
    let mut takes_value = false;
    for tok in words(args) {
        if takes_value {
            takes_value = false;
            continue;
        }
        if let Some(flags) = tok.strip_prefix('-').filter(|f| !f.is_empty() && !f.starts_with('-')) {
            has_f |= flags.contains('f');
            // Options of pkill/pgrep that take a value.
            takes_value = matches!(flags.chars().last(), Some('u' | 'U' | 'g' | 'G' | 'P' | 's' | 't' | 'F'));
            continue;
        }
        if tok.starts_with("--") {
            has_f |= tok == "--full";
            continue;
        }
        let tok = tok.trim_end_matches([';', ')', '`']).to_string();
        return has_f.then_some(tok).filter(|t| !t.is_empty());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn denied(cmd: &str) -> bool {
        check(cmd).is_some()
    }

    // The shapes of real commands that lost or killed jobs, with made-up names.
    #[test]
    fn denies_the_commands_that_failed() {
        let bad = [
            // A wait that never ends: pgrep finds the shell that runs it.
            r#"ssh gpu1 "while pgrep -f 'render.py plan_a' >/dev/null; do sleep 10; done; cd /data/render; cat plan_a.log""#,
            r#"ssh gpu1 'while pgrep -f "run_suite.py small" >/dev/null; do sleep 10; done; cat /data/suite/run.log' "#,
            // pkill kills its own ssh session (exit 255), the rest never runs.
            r#"ssh web1 'pkill -f "wget --mirror"; sudo cp /etc/hosts /etc/hosts.bak'"#,
            r#"ssh gpu1 "sudo pkill -f 'server.sh start' ; sleep 1; sudo /opt/server.sh stop""#,
            // Jobs started by hand.
            r#"ssh gpu1 "cd /tmp/run; (setsid nohup python3 grid.py > grid.log 2>&1 < /dev/null &); sleep 1""#,
            r#"ssh gpu1 "nohup bash -c 'cd /path && command' > /tmp/task.log 2>&1 &""#,
            // Local loops around ssh.
            r#"until ssh gpu1 "grep -q done /tmp/run/out.jsonl 2>/dev/null"; do sleep 60; done"#,
            r#"for n in 1 2 3; do sleep 150; ssh -o ConnectTimeout=10 gpu1 'uptime'; done"#,
            r#"ssh gpu1 'for i in $(seq 1 60); do docker logs app | grep -q ready && break; sleep 10; done'"#,
            r#"sleep 60; ssh web1 'tail -3 wget.log'"#,
            r#"ssh gpu1 "sleep 75; docker ps""#,
            // Detached sessions.
            r#"ssh gpu1 'tmux new -d -s job python3 x.py'"#,
            r#"ssh nas 'screen -dmS job ./x.sh'"#,
            r#"ssh gpu1 'sudo systemd-run --unit=night-test python3 run.py'"#,
            r#"P=$(ssh gpu1 "pgrep -f 'matrix.py long'"); ssh gpu1 "kill $P""#,
            // Secrets in a job's command (all values are fake).
            r#"rjob start gpu1 imp -- env ARCHIVE_API_KEY=abc123 python3 import.py"#,
            r#"bin/rjob start gpu1 imp -- sh -c 'APP_TOKEN=abcdef ./run.sh'"#,
            r#"rjob start gpu1 imp -- curl -s -H 'x-api-key: 0123abcd' http://x/api"#, // gitleaks:allow
            r#"rjob start gpu1 imp -- curl -H "Authorization: Bearer abcdef" http://x"#, // gitleaks:allow
            // A chained rjob call doesn't cover the rest of the line.
            r#"rjob status gpu1; ssh gpu1 'pkill -f job.py'"#,
            // pkill/pgrep with other flags combined.
            r#"ssh gpu1 'pgrep -af title.py'"#,
            r#"ssh gpu1 'pkill -u user -f run.py'"#,
            "ssh gpu1 bash -s <<'EOF'\npkill -f job.py\nEOF",
        ];
        for c in bad {
            assert!(denied(c), "allowed: {c}");
        }
    }

    #[test]
    fn allows_normal_commands() {
        let ok = [
            r#"ssh gpu1 'docker ps --format "{{.Names}} {{.Status}}"'"#,
            r#"ssh gpu1 "pkill -f '[b]atch.py'; sleep 1; pgrep -f '[b]atch' || echo stopped""#,
            r#"ssh gpu1 "pgrep -f 'python3 [g]rid' | tee /tmp/run/grid.pid""#,
            r#"ssh gpu1 'docker restart app && docker logs app --tail 5 2>&1'"#,
            r#"ssh gpu1 'tail -n 20 -F ~/run/run.log' 2>&1 | grep -E --line-buffered "Traceback|Error""#,
            r#"for h in gpu1 nas; do ssh $h uptime; done"#,
            r#"ssh gpu1 'sleep 2; curl -s localhost:8080/queue'"#,
            r#"pkill -f "devserver --port 8080""#,
            r#"until curl -s https://app.example.com/health | grep -q 200; do sleep 5; done"#,
            r#"ssh-keygen -l -f ~/.ssh/id_ed25519.pub; sleep 60"#,
            // Secrets the right way, or as variables expanded by the job.
            r#"rjob start gpu1 imp --env-file secrets.enc.env --env-key ARCHIVE_API_KEY -- python3 -u import.py"#,
            r#"rjob start gpu1 imp --env-file f.enc.env -- sh -c 'curl -H "x-api-key: $ARCHIVE_API_KEY" http://x'"#,
            r#"bin/rjob start gpu1 imp -- sh -c 'KEY_COUNT=3 BATCH_SIZE=10 ./run.sh'"#,
            // rjob calls: their job commands may loop and sleep.
            r#"rjob until gpu1 --max 3min -- sh -c 'docker logs app 2>&1 | grep -q ready'"#,
            "ssh gpu1 'cd ~/work && python3 - <<\"EOF\"\nfor f in x: time.sleep(60)\nEOF'",
            r#"rjob start gpu1 wait-app --max 15min -- sh -c 'until docker logs app | grep -q ready; do sleep 10; done'"#,
            r#"cd ~/code/project && bin/rjob start gpu1 vid --then "compare" -- python3 render.py"#,
            r#"/home/user/code/project/bin/rjob stop gpu1 vid"#,
            // Heredoc data that mentions the patterns (docs, log entries).
            "cat >> log/x.md <<'EOF'\nThe wait `while pgrep -f job.py; do sleep 10; done` over ssh never ended; pkill -f too.\nEOF\nssh gpu1 uptime",
            "python3 - <<'EOF'\ns = 'ssh gpu1 \"nohup x &\"'\nEOF",
            r#"ssh gpu1 'nohup ./x.sh & disown' # rjob-ok: testing the guard's escape hatch"#,
            r#"ssh gpu1 'docker exec app python3 /tmp/tool.py diff a.png b.png 2>&1'"#,
            // Local pgrep next to an unrelated ssh call.
            r#"pgrep -f "devserver --port 0" || echo "no server left"; ssh nas "ls -ld /tmp/test" 2>&1"#,
            r#"ssh -o ConnectTimeout=5 gpu1 "curl -s -m3 http://localhost:8080/"; sleep 5; pgrep -fl 'dev.*server'"#,
            "ssh gpu1 bash -s <<'EOF'\ndocker ps\nEOF",
        ];
        for c in ok {
            assert!(!denied(c), "denied: {c}\n  reason: {:?}", check(c));
        }
    }

    #[test]
    fn segment_split() {
        assert_eq!(segments("a; b && c | d 2>&1 &>/dev/null"), vec!["a", "b", "c", "d 2>&1 &>/dev/null"]);
        assert_eq!(segments(r#"ssh x 'a; b' ; c"#), vec![r#"ssh x 'a; b'"#, "c"]);
        assert!(is_rjob("FOO=1 bin/rjob start gpu1 x -- true"));
        assert!(is_rjob("rjob status"));
        assert!(!is_rjob("echo rjob"));
    }

    #[test]
    fn pattern_of_f_calls() {
        assert_eq!(f_pattern(" -f 'job.py'"), Some("job.py".into()));
        assert_eq!(f_pattern(" -af job.py"), Some("job.py".into()));
        assert_eq!(f_pattern(" -u user -f run.py"), Some("run.py".into()));
        assert_eq!(f_pattern(" job.py"), None);
        assert_eq!(f_pattern(" -x nginx"), None);
        assert_eq!(f_pattern(" -f 'python3 [g]rid' | tee x"), Some("python3 [g]rid".into()));
        assert_eq!(f_pattern(r#" -f "wget --mirror"; sudo cp"#), Some("wget --mirror".into()));
    }
}
