//! The hosts rjob may run jobs on: `~/.config/agent-tools/rjob.toml`, per machine.
//! A host that isn't listed is refused, so leaving one out is how you protect it.

use std::path::PathBuf;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    hosts: Vec<String>,
}

fn path() -> Result<PathBuf, String> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => PathBuf::from(std::env::var_os("HOME").ok_or("HOME not set")?).join(".config"),
    };
    Ok(base.join("agent-tools/rjob.toml"))
}

fn parse(text: &str) -> Result<Vec<String>, String> {
    let c: Config = toml::from_str(text).map_err(|e| e.to_string())?;
    if c.hosts.is_empty() {
        return Err("`hosts` is empty".into());
    }
    // The name goes to ssh as an argument and into file names.
    let ok = |h: &String| {
        !h.starts_with(['-', '.'])
            && !h.is_empty()
            && h.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    match c.hosts.iter().find(|h| !ok(h)) {
        Some(h) => Err(format!("{h:?} is not an ssh host name")),
        None => Ok(c.hosts),
    }
}

pub fn allowed() -> Result<Vec<String>, String> {
    let p = path()?;
    let text = std::fs::read_to_string(&p).map_err(|e| {
        format!("{}: {e}. List the ssh hosts jobs may run on there, e.g. hosts = [\"gpu1\"]", p.display())
    })?;
    parse(&text).map_err(|e| format!("{}: {e}", p.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_list() {
        assert_eq!(parse("hosts = [\"gpu1\", \"nas.lan\"]").unwrap(), ["gpu1", "nas.lan"]);
        for bad in ["", "hosts = []", "hosts = [\"-oProxyCommand=x\"]", "hosts = [\"a b\"]", "host = [\"a\"]"]
        {
            assert!(parse(bad).is_err(), "{bad:?} accepted");
        }
    }
}
