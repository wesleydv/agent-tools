//! A repo's worktrees. Records are shared by all of them, so a record says which one
//! its files are in: `main` for the main checkout, `worktrees/<id>` (git's own name,
//! which survives a move) for a linked one.

use crate::{Repo, git};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const MAIN: &str = "main";

pub struct Worktree {
    pub path: PathBuf,
    head: String,
    pub branch: Option<String>,
    /// None: git can't open it (its directory or `.git` file is missing or broken).
    pub id: Option<String>,
    git_dir: PathBuf,
}

/// The id of the worktree whose git dir is `git_dir`, or None if it isn't one of `common`'s.
pub fn id(common: &Path, git_dir: &Path) -> Option<String> {
    let real = |p: &Path| p.canonicalize().ok();
    let (common, git_dir) = (real(common)?, real(git_dir)?);
    let rel = git_dir.strip_prefix(&common).ok()?;
    Some(if rel.as_os_str().is_empty() { MAIN.into() } else { rel.to_string_lossy().into_owned() })
}

/// Every worktree with files, the main checkout first.
pub fn list(repo: &Repo) -> Result<Vec<Worktree>> {
    let mut all = Vec::new();
    for entry in git::out(&["worktree", "list", "--porcelain", "-z"])?.split("\0\0") {
        let get = |key: &str| entry.split('\0').find_map(|l| l.strip_prefix(key));
        let Some(path) = get("worktree ").map(PathBuf::from) else { continue };
        if entry.split('\0').any(|l| l == "bare") {
            continue;
        }
        let (id, git_dir) = open(repo, &path).unzip();
        all.push(Worktree {
            head: get("HEAD ").unwrap_or_default().to_string(),
            branch: get("branch ").map(|b| b.trim_start_matches("refs/heads/").to_string()),
            path,
            id,
            git_dir: git_dir.unwrap_or_default(),
        });
    }
    Ok(all)
}

fn open(repo: &Repo, path: &Path) -> Option<(String, PathBuf)> {
    let real = path.canonicalize().ok()?;
    if repo.root.canonicalize().ok()? == real {
        return Some((repo.here.clone(), repo.git_dir.clone()));
    }
    let o = git::out_in(path, &["rev-parse", "--show-toplevel", "--absolute-git-dir"]).ok()?;
    let (top, git_dir) = o.trim_end().split_once('\n')?;
    // Without its `.git` file, git would answer for a repo further up.
    if Path::new(top).canonicalize().ok()? != real {
        return None;
    }
    Some((id(&repo.common, Path::new(git_dir))?, git_dir.into()))
}

/// The worktree called `id`. None when it was removed; an error when that can't be told
/// from one git can't open.
pub fn find(repo: &Repo, id: &str) -> Result<Option<Worktree>> {
    let mut all = list(repo)?;
    if let Some(i) = all.iter().position(|w| w.id.as_deref() == Some(id)) {
        return Ok(Some(all.swap_remove(i)));
    }
    if let Some(w) = all.iter().find(|w| w.id.is_none() && w.path.exists()) {
        bail!(
            "git can't open the worktree {}, so whether it has uncommitted files is unknown",
            w.path.display()
        );
    }
    Ok(None)
}

pub enum Merged {
    Yes,
    /// Every commit's patch is there, under other hashes (cherry-picked).
    AsOtherCommits,
    /// This many commits aren't.
    No(usize),
}

impl Worktree {
    pub fn dirty(&self) -> Result<Vec<String>> {
        git::dirty_in(&self.path).with_context(|| format!("reading the worktree {}", self.path.display()))
    }

    pub fn merged_into(&self, base: &str) -> Result<Merged> {
        let base = format!("refs/heads/{base}");
        let count = |merges: &[&str]| -> Result<usize> {
            let range = format!("{base}..{}", self.head);
            Ok(git::out(&[&["rev-list", "--count"], merges, &[&range]].concat())?.trim().parse()?)
        };
        if count(&[])? == 0 {
            return Ok(Merged::Yes);
        }
        // `git cherry` skips merge commits, which can hold changes of their own.
        let new = git::out(&["cherry", &base, &self.head])?.lines().filter(|l| l.starts_with('+')).count();
        Ok(match new + count(&["--merges"])? {
            0 => Merged::AsOtherCommits,
            n => Merged::No(n),
        })
    }

    /// Seconds since the last checkout, commit, `git add` or edit of a dirty file.
    pub fn idle(&self, dirty: &[String]) -> i64 {
        let git_files = ["HEAD", "index"].iter().map(|f| self.git_dir.join(f));
        let files = git_files.chain(dirty.iter().map(|f| self.path.join(f)));
        files.filter(|p| p.symlink_metadata().is_ok()).map(|p| idle_secs(&p)).min().unwrap_or(0)
    }
}

/// Seconds since a path was last changed. A deleted file has no mtime of its
/// own; its directory's is the closest thing.
pub fn idle_secs(p: &Path) -> i64 {
    let m = std::fs::metadata(p).or_else(|_| std::fs::metadata(p.parent().unwrap_or(Path::new("."))));
    match m.and_then(|m| m.modified()) {
        Ok(t) => SystemTime::now().duration_since(t).map(|d| d.as_secs() as i64).unwrap_or(0),
        Err(_) => 0,
    }
}
