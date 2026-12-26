//! start / claim / commit / hold / done / status / check.

use crate::store::{self, Record, Store};
use crate::worktree::{self, Merged, Worktree, idle_secs};
use crate::{Repo, git, watch};
use anyhow::{Result, bail};
use chrono::Local;
use std::path::Path;

fn norm(files: &[String]) -> Vec<String> {
    files.iter().map(|f| f.trim_start_matches("./").to_string()).collect()
}

/// Claims and commits happen in the record's own worktree. One without a worktree
/// (from before 0.4) gets this one.
fn must_be_here(repo: &Repo, rec: &mut Record) -> Result<()> {
    match rec.worktree() {
        Some(w) if w != repo.here => {
            let at = worktree::find(repo, w)?.map(|t| t.path.display().to_string());
            bail!(
                "'{}' belongs to the worktree {}; work there, or `work start {}` here to move it",
                rec.slug,
                at.as_deref().unwrap_or("that was removed"),
                rec.slug
            )
        }
        Some(_) => {}
        None => rec.set("worktree", &repo.here),
    }
    Ok(())
}

/// The record's worktree and what is dirty there; None when that worktree was removed.
fn home(repo: &Repo, rec: &Record) -> Result<Option<(Worktree, Vec<String>)>> {
    let Some(t) = worktree::find(repo, rec.worktree().unwrap_or(&repo.here))? else { return Ok(None) };
    let dirty = t.dirty()?;
    Ok(Some((t, dirty)))
}

fn claim_into(repo: &Repo, rec: &mut Record, files: &[String]) -> Result<()> {
    let others = repo.store.all()?;
    for f in files {
        if let Some(o) = Store::owner(&others, &repo.here, f, Some(&rec.slug)) {
            bail!(
                "{f} is already named by record '{}' ({}); leave it, or ask whoever owns it",
                o.slug,
                o.agent()
            );
        }
        if !rec.files.contains(f) {
            rec.files.push(f.clone());
        }
    }
    Ok(())
}

/// Of `dirty`, not dirty when `rec` started, named by no record: probably this
/// agent's forgotten edits (a shell edit, a generated file), or a concurrent
/// agent's it hasn't claimed yet.
fn unnamed_since(repo: &Repo, rec: &Record, dirty: Vec<String>) -> Result<Vec<String>> {
    let all = repo.store.all()?;
    let tree = rec.worktree().unwrap_or(&repo.here);
    Ok(dirty
        .into_iter()
        .filter(|p| !rec.snapshot.contains(p) && Store::owner(&all, tree, p, None).is_none())
        .collect())
}

fn list(header: &str, paths: &[String]) {
    if !paths.is_empty() {
        println!("{header}");
        for p in paths {
            println!("  {p}");
        }
    }
}

/// Resumed in another worktree than its own: it moves, unless that would leave its
/// uncommitted files behind without an owner.
fn move_here(repo: &Repo, rec: &mut Record) -> Result<()> {
    let from = match home(repo, rec)? {
        Some((t, dirty)) => {
            let left: Vec<_> = rec.files.iter().filter(|f| dirty.contains(f)).cloned().collect();
            if !left.is_empty() {
                bail!(
                    "'{}' has uncommitted files in the worktree {}:\n{}\ncontinue there, or use another slug here",
                    rec.slug,
                    t.path.display(),
                    left.iter().map(|f| format!("  {f}")).collect::<Vec<_>>().join("\n")
                );
            }
            t.path.display().to_string()
        }
        None => "a worktree that was removed".into(),
    };
    println!("moved '{}' here from {from}", rec.slug);
    rec.files.clear();
    rec.snapshot = git::dirty()?;
    rec.save_snapshot()
}

pub fn start(repo: &Repo, slug: &str, agent: &str) -> Result<i32> {
    if !store::valid_slug(slug) {
        bail!("slug: lowercase letters, digits, . _ - only, starting with a letter or digit");
    }
    let _lock = repo.store.lock()?;
    if repo.store.exists(slug) {
        let mut rec = repo.store.load(slug)?;
        if rec.worktree().is_some_and(|w| w != repo.here) {
            move_here(repo, &mut rec)?;
        }
        rec.set("worktree", &repo.here);
        println!("resumed '{slug}' (opened {} by {})", rec.get("started").unwrap_or("?"), rec.agent());
        if let Some(h) = rec.get("hold") {
            println!("  hold: {h}");
        }
        for f in &rec.files {
            println!("  named: {f}");
        }
        if agent != "unknown" {
            rec.set("agent", agent);
        }
        rec.touch();
        rec.save()?;
    } else {
        let rec = repo.store.create(slug, agent, &repo.here, git::dirty()?)?;
        println!("opened '{slug}' ({agent}); {} path(s) already dirty are not yours", rec.snapshot.len());
    }
    Ok(0)
}

pub fn claim(repo: &Repo, slug: &str, files: &[String]) -> Result<i32> {
    let _lock = repo.store.lock()?;
    let mut rec = repo.store.load(slug)?;
    must_be_here(repo, &mut rec)?;
    claim_into(repo, &mut rec, &norm(files))?;
    rec.touch();
    rec.save()?;
    Ok(0)
}

pub fn commit(repo: &Repo, slug: &str, message: &[String], no_push: bool, files: &[String]) -> Result<i32> {
    let files = norm(files);
    let lock = repo.store.lock()?;
    let mut rec = repo.store.load(slug)?;
    must_be_here(repo, &mut rec)?;
    claim_into(repo, &mut rec, &files)?;
    rec.touch();
    rec.save()?;
    drop(lock);

    // Stage exactly these paths (adds, edits, deletions), then commit only them:
    // whatever else is staged in the shared index stays staged and out of this commit.
    // A deletion already staged (`git rm`) is in neither the tree nor the index, so
    // `git add` can't match it; `git commit -- <path>` still takes it from HEAD.
    let mut to_add = Vec::new();
    for f in &files {
        if Path::new(f).symlink_metadata().is_ok() || git::ok(&["ls-files", "--error-unmatch", "--", f]) {
            to_add.push(f.clone());
        } else if !git::ok(&["cat-file", "-e", &format!("HEAD:{f}")]) {
            bail!("{f}: not in the working tree, the index or HEAD; nothing committed");
        }
    }
    if !to_add.is_empty() {
        let mut add = vec!["add".to_string(), "-A".into(), "--".into()];
        add.extend(to_add);
        if !git::run(&add)? {
            bail!("git add failed; nothing committed");
        }
    }
    let mut c = vec!["commit".to_string()];
    for m in message {
        c.push("-m".into());
        c.push(m.clone());
    }
    c.push("--".into());
    c.extend(files.iter().cloned());
    if !git::run(&c)? {
        bail!("commit refused (see above); nothing committed, the files stay named by '{slug}'");
    }

    let head = git::out(&["rev-parse", "--short", "HEAD"])?.trim().to_string();
    if no_push {
        println!("committed {head} (not pushed: --no-push)");
    } else if git::has_upstream() {
        if !git::run(&["push", "--quiet"])? {
            eprintln!("work: push refused (the remote has commits this tree lacks). When no other agent is");
            eprintln!("      mid-edit: git pull --rebase --autostash && git push");
            return Ok(1);
        }
        println!("pushed {head}");
    } else {
        println!("committed {head} (branch has no upstream: not pushed)");
    }
    list(
        &format!(
            "dirty since '{slug}' started, named by no record (yours? commit or claim them; another agent's? leave them):"
        ),
        &unnamed_since(repo, &rec, git::dirty()?)?,
    );
    Ok(0)
}

pub fn hold(repo: &Repo, slug: &str, reason: &str) -> Result<i32> {
    let _lock = repo.store.lock()?;
    let mut rec = repo.store.load(slug)?;
    rec.set("hold", reason);
    rec.touch();
    rec.save()?;
    println!("'{slug}' on hold: {reason}");
    Ok(0)
}

pub fn done(repo: &Repo, slug: &str) -> Result<i32> {
    let _lock = repo.store.lock()?;
    let rec = repo.store.load(slug)?;
    let (place, dirty) = match home(repo, &rec)? {
        Some((t, dirty)) if rec.worktree().is_some_and(|w| w != repo.here) => {
            (format!(" in the worktree {}", t.path.display()), dirty)
        }
        Some((_, dirty)) => (String::new(), dirty),
        None => {
            println!("note: the worktree of '{slug}' was removed; nothing left to check there");
            (String::new(), Vec::new())
        }
    };
    let left: Vec<_> = rec.files.iter().filter(|f| dirty.contains(f)).cloned().collect();
    if !left.is_empty() {
        bail!(
            "'{slug}' still has uncommitted files{place}:\n{}\ncommit them, or `work hold {slug} \"reason\"` and keep the record open",
            left.iter().map(|f| format!("  {f}")).collect::<Vec<_>>().join("\n")
        );
    }
    list(
        &format!("note: dirty since '{slug}' started and named by no record (check they aren't yours):"),
        &unnamed_since(repo, &rec, dirty)?,
    );
    rec.remove()?;
    println!("closed '{slug}'");
    Ok(0)
}

pub fn age(secs: i64) -> String {
    let s = secs.max(0);
    if s >= 86400 {
        format!("{}d{}h", s / 86400, s % 86400 / 3600)
    } else if s >= 3600 {
        format!("{}h{}m", s / 3600, s % 3600 / 60)
    } else {
        format!("{}m", s / 60)
    }
}

pub fn span(s: &str) -> Result<i64> {
    let (n, mult) = match s.chars().last() {
        Some('d') => (&s[..s.len() - 1], 86400),
        Some('h') => (&s[..s.len() - 1], 3600),
        Some('m') => (&s[..s.len() - 1], 60),
        Some('s') => (&s[..s.len() - 1], 1),
        _ => (s, 1),
    };
    Ok(n.parse::<i64>().map_err(|_| anyhow::anyhow!("bad time span {s:?} (use 30m, 2h, 1d)"))? * mult)
}

fn now_epoch() -> i64 {
    Local::now().timestamp()
}

fn rec_idle(rec: &Record) -> i64 {
    rec.get("updated").and_then(store::parse_time).map(|t| now_epoch() - t.timestamp()).unwrap_or(0)
}

/// A worktree with its dirty files; None when git can't read it.
struct Tree {
    wt: Worktree,
    dirty: Option<Vec<String>>,
}

impl Tree {
    fn is(&self, id: &str) -> bool {
        self.wt.id.as_deref() == Some(id)
    }

    /// Dirty files here that no record has named.
    fn orphans(&self, recs: &[Record]) -> Vec<&String> {
        let id = self.wt.id.as_deref().unwrap_or("");
        let dirty = self.dirty.iter().flatten();
        dirty.filter(|p| Store::owner(recs, id, p, None).is_none()).collect()
    }
}

/// Every worktree. An unreadable one is reported, except this one: that is an error.
fn survey(repo: &Repo) -> Result<Vec<Tree>> {
    let all = worktree::list(repo)?;
    let paths: Vec<_> = all.iter().map(|w| w.path.clone()).collect();
    let mut trees = Vec::new();
    for wt in all {
        let here = wt.id.as_deref() == Some(repo.here.as_str());
        let mut dirty = match wt.id.is_some().then(|| wt.dirty()) {
            Some(Err(e)) if here => return Err(e),
            d => d.and_then(Result::ok),
        };
        // A worktree inside another one shows up there as an untracked directory.
        if let Some(d) = &mut dirty {
            d.retain(|f| !(f.ends_with('/') && paths.contains(&wt.path.join(f.trim_end_matches('/')))));
        }
        trees.push(Tree { wt, dirty });
    }
    Ok(trees)
}

/// How many of the record's files are dirty in its own worktree, or why that's unknown.
fn own_dirty<'a>(repo: &Repo, trees: &'a [Tree], rec: &'a Record) -> Result<Vec<&'a String>, &'static str> {
    let id = rec.worktree().unwrap_or(&repo.here);
    match trees.iter().find(|t| t.is(id)) {
        Some(Tree { dirty: Some(d), .. }) => Ok(rec.files.iter().filter(|f| d.contains(f)).collect()),
        Some(_) => Err("its worktree can't be read"),
        None if trees.iter().any(|t| t.wt.id.is_none() && t.wt.path.exists()) => {
            Err("its worktree can't be found")
        }
        None => Err("its worktree was removed"),
    }
}

/// One line on a worktree other than this one. `base` is the main checkout's branch.
fn describe(t: &Tree, recs: &[Record], base: Option<&str>) -> String {
    let Some(dirty) = &t.dirty else {
        return if t.wt.path.exists() {
            "git can't read it: check by hand".into()
        } else {
            "its directory is missing (`git worktree prune` forgets it)".into()
        };
    };
    let mut parts = Vec::new();
    if dirty.is_empty() {
        parts.push("clean".to_string());
    } else {
        parts.push(format!("{} dirty ({} named by no record)", dirty.len(), t.orphans(recs).len()));
    }
    if !t.is(worktree::MAIN) {
        parts.push(match base.map(|b| (b, t.wt.merged_into(b))) {
            Some((b, Ok(Merged::Yes))) => format!("no commits missing from {b}"),
            Some((b, Ok(Merged::AsOtherCommits))) => format!("its commits are on {b} under other hashes"),
            Some((b, Ok(Merged::No(n)))) => format!("{n} commit(s) not on {b}"),
            Some((b, Err(_))) => format!("can't compare it with {b}"),
            None => "no main branch to compare with".into(),
        });
    }
    parts.push(format!("untouched {}", age(t.wt.idle(dirty))));
    parts.join(", ")
}

pub fn status(repo: &Repo) -> Result<i32> {
    let recs = repo.store.all()?;
    let trees = survey(repo)?;
    if recs.is_empty() {
        println!("no open records");
    }
    for r in &recs {
        let mine = own_dirty(repo, &trees, r);
        let hold = r.get("hold").map(|h| format!("  HOLD: {h}")).unwrap_or_default();
        let n = match &mine {
            Ok(m) => format!("{} dirty", m.len()),
            Err(why) => why.to_string(),
        };
        let elsewhere = trees
            .iter()
            .find(|t| r.worktree().is_some_and(|w| w != repo.here && t.is(w)))
            .map(|t| format!("  in {}", t.wt.path.display()))
            .unwrap_or_default();
        println!("{:<32} {:<10} idle {:<7} {n}{elsewhere}{hold}", r.slug, r.agent(), age(rec_idle(r)));
        for f in mine.unwrap_or_default() {
            println!("    {f}");
        }
    }
    let (here, others): (Vec<_>, Vec<_>) = trees.iter().partition(|t| t.is(&repo.here));
    let orphans: Vec<_> = here.iter().flat_map(|t| t.orphans(&recs)).collect();
    if !orphans.is_empty() {
        println!("\ndirty, named by no record (age of last edit):");
        for p in orphans {
            println!("  {:<7} {p}", age(idle_secs(Path::new(p))));
        }
        println!(
            "adopt: read each diff (for config, compare with what runs), then `work start adopt-<slug>` and commit"
        );
    }
    if !others.is_empty() {
        let base = trees.iter().find(|t| t.is(worktree::MAIN)).and_then(|t| t.wt.branch.as_deref());
        println!("\nother worktrees:");
        for t in others {
            let branch = t.wt.branch.as_deref().unwrap_or("no branch");
            println!("  {} [{branch}]: {}", t.wt.path.display(), describe(t, &recs, base));
        }
    }
    Ok(0)
}

/// Problems for the watcher: dirty files without an owner, untouched for
/// `orphan_age`; records without a hold, not updated for `idle`. A linked worktree
/// without a record belongs to an agent that uses plain git there: `status` shows it,
/// but it is no alarm.
pub fn problems(repo: &Repo, orphan_age: i64, idle: i64) -> Result<Vec<String>> {
    let recs = repo.store.all()?;
    let trees = survey(repo)?;
    let mut out = Vec::new();
    for r in &recs {
        let i = rec_idle(r);
        if r.get("hold").is_none() && i >= idle {
            let n = match own_dirty(repo, &trees, r) {
                Ok(m) => format!("{} dirty", m.len()),
                Err(why) => why.to_string(),
            };
            out.push(format!("record '{}' ({}) idle {}, {n}, no hold", r.slug, r.agent(), age(i)));
        }
    }
    for t in &trees {
        let has_record = recs.iter().any(|r| r.worktree().is_some_and(|w| t.is(w)));
        if !(t.is(&repo.here) || t.is(worktree::MAIN) || has_record) {
            continue;
        }
        let place =
            if t.is(&repo.here) { String::new() } else { format!("worktree {}: ", t.wt.path.display()) };
        if t.dirty.is_none() {
            out.push(format!("{place}git can't read it"));
            continue;
        }
        let orphans: Vec<_> =
            t.orphans(&recs).into_iter().filter(|p| idle_secs(&t.wt.path.join(p)) >= orphan_age).collect();
        if !orphans.is_empty() {
            let more = if orphans.len() > 3 { " …" } else { "" };
            let shown: Vec<_> = orphans.iter().take(3).map(|s| s.as_str()).collect();
            out.push(format!(
                "{place}{} dirty file(s) named by no record, untouched > {}: {}{more}",
                orphans.len(),
                age(orphan_age),
                shown.join(" ")
            ));
        }
    }
    Ok(out)
}

pub fn check(repo: &Repo, orphan_age: &str, idle: &str, notify: bool) -> Result<i32> {
    let found = problems(repo, span(orphan_age)?, span(idle)?)?;
    if found.is_empty() {
        return Ok(0);
    }
    for p in &found {
        println!("{p}");
    }
    if notify {
        let name = repo.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        watch::notify_throttled(
            &repo.store.dir.join(".notified"),
            &found,
            &format!("{} item(s) left behind in {name}: run work status", found.len()),
        )?;
    }
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_and_ages() {
        assert_eq!(span("2h").unwrap(), 7200);
        assert_eq!(span("30m").unwrap(), 1800);
        assert_eq!(span("1d").unwrap(), 86400);
        assert!(span("x").is_err());
        assert_eq!(age(3 * 3600 + 12 * 60), "3h12m");
        assert_eq!(age(90000), "1d1h");
    }
}
