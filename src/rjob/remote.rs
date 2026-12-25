//! The host side: bash scripts sent over `ssh <host> bash -s` on stdin.
//!
//! Nothing of rjob is installed on a host. Each command is one script, and the
//! only quoting layer is `q()` for the values put into it, so the local shell,
//! ssh and the remote shell never see the job's command as text to re-parse.

use std::io::Write;
use std::process::{Command, Stdio};

/// Quote one word for bash: `it's` becomes `'it'\''s'`.
pub fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

pub struct Output {
    /// ssh's exit code: the script's, or 255 when ssh itself failed.
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Run `script` on `host`. Your ssh config applies (a ControlMaster makes it fast).
pub fn run(host: &str, script: &str) -> std::io::Result<Output> {
    let mut child = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=4",
            host,
            "bash -s",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().expect("piped stdin").write_all(script.as_bytes())?;
    let out = child.wait_with_output()?;
    Ok(Output {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// Line the start script prints as its very last step; nothing else means started.
pub const STARTED: &str = "rjob-started";

/// Exit codes of the start script when it refused before creating anything.
pub const REFUSED_RUNNING: i32 = 10;
pub const REFUSED_EXISTS: i32 = 11;
pub const REFUSED_NO_CWD: i32 = 12;

pub struct StartSpec<'a> {
    pub name: &'a str,
    pub cwd: Option<&'a str>,
    pub mem: Option<&'a str>,
    pub max: Option<&'a str>,
    pub root: bool,
    pub then: Option<&'a str>,
    /// A local script's contents, copied to `<dir>/script` and run with bash.
    pub script: Option<&'a [u8]>,
    /// The command, or the script's arguments when `script` is set.
    pub argv: &'a [String],
    /// Files or directories whose size/mtime count as progress (relative to cwd).
    pub progress: &'a [String],
    /// Secrets for the job's environment: (name, value). Passed as systemd
    /// credentials, never in argv, the unit's properties or rjob's records.
    pub secrets: &'a [(String, String)],
    /// This run's id (see `state::Entry::run`).
    pub run: &'a str,
}

/// Common start of every script: the job's dir and unit name.
fn prelude(name: &str) -> String {
    format!("set -eu\nname={}\nd=\"$HOME/.rjob/$name\"\nunit=\"rjob-$name\"\n", q(name))
}

pub fn start_script(s: &StartSpec) -> String {
    let mut out = prelude(s.name);
    out.push_str(&format!(
        r#"if [ -e "$d" ]; then
  if systemctl is-active --quiet "$unit"; then echo "rjob: $unit is running" >&2; exit {running}; fi
  echo "rjob: $d is left from an earlier run (rjob rm <host> $name)" >&2; exit {exists}
fi
if [ -n "$(systemctl list-units --all --no-legend "$unit.service")" ]; then
  echo "rjob: unit $unit exists without a state dir" >&2; exit {running}
fi
cwd={cwd}
[ -d "$cwd" ] || {{ echo "rjob: no directory $cwd" >&2; exit {nocwd}; }}
mkdir -p "$d"
"#,
        running = REFUSED_RUNNING,
        exists = REFUSED_EXISTS,
        nocwd = REFUSED_NO_CWD,
        cwd = s.cwd.map(q).unwrap_or_else(|| "\"$HOME\"".into()),
    ));
    // The record of what ran, for status and for a later session.
    let cmd_words: Vec<String> = s.argv.iter().map(|a| q(a)).collect();
    out.push_str(&format!(
        "printf '%s\\n' {script_word}{words} > \"$d/cmd\"\n",
        script_word = if s.script.is_some() { "'<script>' " } else { "" },
        words = cmd_words.join(" "),
    ));
    out.push_str("printf '%s\\n' \"$cwd\" > \"$d/cwd\"\n");
    out.push_str(&format!("printf '%s' {} > \"$d/run\"\n", q(s.run)));
    out.push_str(&format!("printf '%s' {} > \"$d/then\"\n", q(s.then.unwrap_or(""))));
    out.push_str(
        "date +%s > \"$d/started\"\ncat /proc/sys/kernel/random/boot_id > \"$d/boot_id\"\n: > \"$d/progress\"\n",
    );
    for p in s.progress {
        // Absolute, `~/…` or relative to the job's working directory.
        out.push_str(&format!(
            "p={}; case \"$p\" in /*) ;; \"~/\"*) p=\"$HOME/${{p#\\~/}}\" ;; *) p=\"$cwd/$p\" ;; esac; printf '%s\\n' \"$p\" >> \"$d/progress\"\n",
            q(p)
        ));
    }
    if let Some(body) = s.script {
        out.push_str(&format!("base64 -d > \"$d/script\" <<'RJOB_EOF'\n{}\nRJOB_EOF\n", base64(body)));
    }

    if !s.secrets.is_empty() {
        // The values exist on the host only here: in this script (ssh stdin), piped
        // by the printf builtin (no argv) into root-only files on tmpfs, which
        // LoadCredential copies into the unit's private credential dir. The EXIT
        // trap deletes them as soon as systemd-run returns, on every path.
        out.push_str(
            "cdir=\"/run/rjob-cred/$name\"\ntrap 'sudo -n rm -rf \"$cdir\"' EXIT\nsudo -n install -d -m 700 \"$cdir\"\n",
        );
        for (k, v) in s.secrets {
            out.push_str(&format!(
                "printf '%s' {} | sudo -n sh -c 'umask 077; cat > \"$1\"' rjob \"$cdir/{k}\"\n",
                q(v)
            ));
        }
        let names: Vec<&str> = s.secrets.iter().map(|(k, _)| k.as_str()).collect();
        out.push_str(&format!("printf '%s\\n' {} > \"$d/env\"\n", names.join(" ")));
    }

    let mut run =
        String::from("sudo -n systemd-run --quiet --unit=\"$unit\" --collect --expand-environment=no \\\n");
    if !s.secrets.is_empty() {
        // Type=exec: systemd-run returns after the exec, so the credentials have
        // been read before the trap deletes their source files.
        run.push_str("  -p Type=exec \\\n");
        for (k, _) in s.secrets {
            run.push_str(&format!("  -p LoadCredential={k}:\"$cdir/{k}\" \\\n"));
        }
    }
    if !s.root {
        run.push_str("  --uid=\"$(id -u)\" --gid=\"$(id -g)\" --setenv=HOME=\"$HOME\" \\\n");
    }
    run.push_str(
        "  -p WorkingDirectory=\"$cwd\" -p StandardOutput=append:\"$d/out.log\" -p StandardError=append:\"$d/out.log\" \\\n",
    );
    if let Some(mem) = s.mem {
        run.push_str(&format!("  -p MemoryMax={} -p MemorySwapMax=0 \\\n", q(mem)));
    }
    if let Some(max) = s.max {
        run.push_str(&format!("  -p RuntimeMaxSec={} \\\n", q(max)));
    }
    // Runs after every way the unit can end (exit, kill, OOM, timeout, stop).
    // Only a host crash or reboot skips it; boot_id covers that.
    run.push_str(
        "  -p \"ExecStopPost=/bin/sh -c 'echo \\\"\\$SERVICE_RESULT \\$EXIT_CODE \\$EXIT_STATUS\\\" > $d/end'\" \\\n",
    );
    run.push_str("  -- ");
    if !s.secrets.is_empty() {
        // Each credential becomes an environment variable of the job.
        run.push_str(
            "bash -c 'for f in \"$CREDENTIALS_DIRECTORY\"/*; do export \"${f##*/}=$(cat \"$f\")\"; done; exec \"$@\"' rjob-env ",
        );
    }
    if s.script.is_some() {
        run.push_str("bash \"$d/script\" ");
    }
    run.push_str(&cmd_words.join(" "));
    out.push_str(&run);
    out.push_str(
        " || { rc=$?; sudo -n rm -rf \"$d\"; echo \"rjob: systemd-run failed ($rc)\" >&2; exit $rc; }\n",
    );
    out.push_str(&format!("echo {STARTED}\n"));
    out
}

/// One `|`-separated line per job (see `state::Remote::parse`). `names` empty: all jobs.
pub fn status_script(names: &[&str]) -> String {
    let filter = if names.is_empty() {
        "*/".to_string()
    } else {
        names.iter().map(|n| format!("{}/", q(n))).collect::<Vec<_>>().join(" ")
    };
    format!(
        r#"cd "$HOME/.rjob" 2>/dev/null || exit 0
boot=$(cat /proc/sys/kernel/random/boot_id)
for j in {filter}; do
  n=${{j%/}}
  [ -f "$n/started" ] || continue
  a=$(systemctl is-active "rjob-$n.service" 2>/dev/null || true)
  e=$(cat "$n/end" 2>/dev/null || true)
  em=$(stat -c %Y "$n/end" 2>/dev/null || true)
  s=0; [ -e "$n/stopped" ] && s=1
  ls=$(stat -c %s "$n/out.log" 2>/dev/null || echo 0)
  lm=$(stat -c %Y "$n/out.log" 2>/dev/null || true)
  ps=0; pm=
  if [ -f "$n/progress" ]; then
    while IFS= read -r p; do
      [ -n "$p" ] || continue
      if st=$(stat -c '%s %Y' -- "$p" 2>/dev/null); then
        ps=$((ps + ${{st% *}})); t=${{st#* }}
        if [ -z "$pm" ] || [ "$t" -gt "$pm" ]; then pm=$t; fi
      fi
    done < "$n/progress"
  fi
  mem=; cpu=
  if [ "$a" = active ]; then
    mem=$(systemctl show -p MemoryCurrent --value "rjob-$n.service" 2>/dev/null || true)
    cpu=$(systemctl show -p CPUUsageNSec --value "rjob-$n.service" 2>/dev/null || true)
    case "$mem" in ''|*[!0-9]*) mem= ;; esac
    case "$cpu" in ''|*[!0-9]*) cpu= ;; esac
  fi
  ll=$(sudo -n tail -n 1 "$n/out.log" 2>/dev/null | tr -d '\r' | cut -c1-200)
  r=$(cat "$n/run" 2>/dev/null || true)
  printf 'job|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s\n' "$n" "$a" "$(cat "$n/started")" "$(cat "$n/boot_id")" "$boot" "$e" "$em" "$s" "$ls" "$lm" "$ps" "$pm" "$mem" "$cpu" "$r" "$ll"
done
echo now"|$(date +%s)"
"#
    )
}

pub fn log_script(name: &str, lines: u32) -> String {
    format!(
        "{}[ -d \"$d\" ] || {{ echo \"rjob: no job $name\" >&2; exit 1; }}\nsudo -n tail -n {lines} \"$d/out.log\" 2>/dev/null || true\n",
        prelude(name)
    )
}

/// Marks the stop as ours (systemd reports a stopped unit as `success`), then
/// stops the unit: SIGTERM to its whole cgroup, SIGKILL after TimeoutStopSec.
pub fn stop_script(name: &str) -> String {
    format!(
        r#"{}[ -d "$d" ] || {{ echo "rjob: no job $name" >&2; exit 1; }}
if ! systemctl is-active --quiet "$unit"; then echo "rjob: $unit is not running" >&2; exit 2; fi
touch "$d/stopped"
sudo -n systemctl stop "$unit"
"#,
        prelude(name)
    )
}

/// A bounded foreground wait: run `argv` every `every` seconds until it exits 0
/// or `max` seconds pass. Prints `met <secs> <checks>` or `notmet <secs> <checks> <rc>`,
/// then the last check's output. The check runs from this script (stdin), so
/// a `pgrep -f` in it can't match the command line of its own shell.
pub fn until_script(argv: &[String], every: u64, max: u64) -> String {
    let words: Vec<String> = argv.iter().map(|a| q(a)).collect();
    format!(
        r#"t0=$(date +%s); n=0; out=$(mktemp)
while :; do
  n=$((n+1))
  rc=0; {cmd} > "$out" 2>&1 < /dev/null || rc=$?
  if [ $rc -eq 0 ]; then echo "met $(( $(date +%s) - t0 )) $n"; tail -n 15 "$out"; rm -f "$out"; exit 0; fi
  if [ $(( $(date +%s) - t0 + {every} )) -gt {max} ]; then echo "notmet $(( $(date +%s) - t0 )) $n $rc"; tail -n 15 "$out"; rm -f "$out"; exit 0; fi
  sleep {every}
done
"#,
        cmd = words.join(" ")
    )
}

pub fn rm_script(name: &str) -> String {
    format!(
        r#"{}if systemctl is-active --quiet "$unit"; then echo "rjob: $unit is running (rjob stop first)" >&2; exit 2; fi
sudo -n rm -rf -- "$d"
"#,
        prelude(name)
    )
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4 + data.len() / 57);
    for (i, c) in data.chunks(3).enumerate() {
        if i > 0 && i % 19 == 0 {
            out.push('\n'); // 76-character lines, as base64 -d expects at most
        }
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(q("plain"), "'plain'");
        assert_eq!(q("it's"), r"'it'\''s'");
        assert_eq!(q("$HOME \"x\""), "'$HOME \"x\"'");
    }

    #[test]
    fn base64_matches_reference() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert!(base64(&[0u8; 100]).lines().all(|l| l.len() <= 76));
    }

    fn spec<'a>(argv: &'a [String]) -> StartSpec<'a> {
        StartSpec {
            name: "t1",
            cwd: None,
            mem: None,
            max: None,
            root: false,
            then: None,
            script: None,
            argv,
            progress: &[],
            secrets: &[],
            run: "r1",
        }
    }

    #[test]
    fn start_runs_as_user_with_literal_args() {
        let argv = vec!["sh".to_string(), "-c".into(), "echo $HOME; it's".into()];
        let s = start_script(&spec(&argv));
        assert!(s.contains("--expand-environment=no"));
        assert!(s.contains("--uid=\"$(id -u)\""));
        assert!(s.contains(r"-- 'sh' '-c' 'echo $HOME; it'\''s'"));
        assert!(s.trim_end().ends_with(STARTED));
        assert!(!s.contains("MemoryMax"));
    }

    #[test]
    fn start_root_and_limits() {
        let argv = vec!["true".to_string()];
        let mut sp = spec(&argv);
        sp.root = true;
        sp.mem = Some("40G");
        sp.max = Some("5h");
        let s = start_script(&sp);
        assert!(!s.contains("--uid"));
        assert!(s.contains("-p MemoryMax='40G' -p MemorySwapMax=0"));
        assert!(s.contains("-p RuntimeMaxSec='5h'"));
    }

    #[test]
    fn secrets_never_reach_argv_or_properties() {
        let argv = vec!["python3".to_string(), "import.py".into()];
        let secrets = vec![("ARCHIVE_API_KEY".to_string(), "s3cr'et".to_string())];
        let mut sp = spec(&argv);
        sp.secrets = &secrets;
        let s = start_script(&sp);
        // The value appears once: piped by the printf builtin into the credential file.
        assert_eq!(s.matches(r"s3cr'\''et").count(), 1);
        let value_line = s.lines().find(|l| l.contains(r"s3cr'\''et")).unwrap();
        assert!(value_line.starts_with("printf '%s' "), "{value_line}");
        assert!(s.contains("-p Type=exec"));
        assert!(s.contains("-p LoadCredential=ARCHIVE_API_KEY:\"$cdir/ARCHIVE_API_KEY\""));
        assert!(s.contains("trap 'sudo -n rm -rf \"$cdir\"' EXIT"));
        let run = &s[s.find("systemd-run").unwrap()..];
        assert!(!run.contains("s3cr"), "secret in the systemd-run call");
        assert!(run.contains("rjob-env 'python3' 'import.py'"));
    }

    #[test]
    fn start_script_file() {
        let argv = vec!["arg1".to_string()];
        let mut sp = spec(&argv);
        sp.script = Some(b"echo hi\n");
        let s = start_script(&sp);
        assert!(s.contains("base64 -d > \"$d/script\""));
        assert!(s.contains("-- bash \"$d/script\" 'arg1'"));
    }
}
