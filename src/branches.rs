//! Work that is not merged into the main tree yet. There is no list to maintain: a worktree with a recent
//! commit joins by itself and leaves once merged. If several worktrees changed a file, the latest change to that file wins.
use crate::config::Repo;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

pub struct Worktree {
    pub path: PathBuf,
    pub head: String,
    pub time: SystemTime,
}

pub fn git(tree: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(tree)
        .args(["-c", "core.quotepath=off"])
        .args(args);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000); // no console window
    let out = cmd.output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Is everything of commit `old` already in `new`?
pub fn contains(repo: &Repo, new: &str, old: &str) -> bool {
    git(&repo.path, &["merge-base", "--is-ancestor", old, new]).is_some()
}

/// How the files of a worktree are shown in answers.
pub fn shown_name(repo: &Repo, tree: &Worktree) -> String {
    repo.worktree_name.replace(
        "{}",
        &tree.path.file_name().unwrap_or_default().to_string_lossy(),
    )
}

/// (git directory of this tree, git directory shared by all worktrees)
fn git_dirs(tree: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = tree.join(".git");
    if dot_git.is_dir() {
        return Some((dot_git.clone(), dot_git));
    }
    let link = std::fs::read_to_string(&dot_git).ok()?;
    let own = tree.join(link.strip_prefix("gitdir:")?.trim());
    let shared = own.parent()?.parent()?.to_path_buf();
    Some((own, shared))
}

pub fn shared_git_dir(tree: &Path) -> Option<PathBuf> {
    git_dirs(tree).map(|d| d.1)
}

fn last_commit(git_dir: &Path) -> Option<(String, SystemTime)> {
    let log = git_dir.join("logs/HEAD");
    let time = log.metadata().ok()?.modified().ok()?;
    let head = std::fs::read_to_string(log)
        .ok()?
        .lines()
        .last()?
        .split(' ')
        .nth(1)?
        .to_string();
    Some((head, time))
}

/// Head of the main tree and its active worktrees, newest first. Reads files only, never runs git.
pub fn active(repo: &Repo) -> (String, Vec<Worktree>) {
    let Some((own, shared)) = git_dirs(&repo.path) else {
        return Default::default();
    };
    let main = last_commit(&own).map(|x| x.0).unwrap_or_default();
    let max_age = Duration::from_secs(repo.worktree_hours * 3600);
    let is_recent = |time: SystemTime| {
        SystemTime::now()
            .duration_since(time)
            .unwrap_or(Duration::ZERO)
            < max_age
    };
    let mut trees = vec![];
    for entry in std::fs::read_dir(shared.join("worktrees"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let dir = entry.path();
        // Most worktrees are old; their logs can be long, so look at the date before reading anything.
        if !dir
            .join("logs/HEAD")
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(is_recent)
        {
            continue;
        }
        let Some((head, time)) = last_commit(&dir) else {
            continue;
        };
        let on_branch =
            std::fs::read_to_string(dir.join("HEAD")).is_ok_and(|s| s.starts_with("ref:"));
        let path = std::fs::read_to_string(dir.join("gitdir"))
            .ok()
            .and_then(|s| Path::new(s.trim()).parent().map(Path::to_path_buf));
        if let (true, Some(path)) = (on_branch, path)
            && path.is_dir()
            && path.canonicalize().ok() != repo.path.canonicalize().ok()
        {
            trees.push(Worktree { path, head, time });
        }
    }
    trees.sort_by_key(|t| std::cmp::Reverse(t.time));
    (main, trees)
}

/// What was found out about a worktree, kept between questions so that git runs only when something changed.
#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Known {
    committed_key: String,
    /// file -> commit time
    committed: HashMap<String, u64>,
    /// file the main tree still has -> when this worktree deleted it
    #[serde(default)]
    deleted: HashMap<String, u64>,
    edited_key: String,
    /// file -> modification time
    edited: HashMap<String, u64>,
}

impl Known {
    /// When this worktree last changed a file, and whether that is not committed yet.
    pub fn change(&self, file: &str) -> Option<(u64, bool)> {
        let edited = self.edited.get(file).map(|t| (*t, true));
        edited.or_else(|| self.committed.get(file).map(|t| (*t, false)))
    }

    pub fn deleted(&self, file: &str) -> Option<u64> {
        self.deleted.get(file).copied()
    }
}

/// Files of each worktree that differ from the main tree, by worktree.
///
/// When several worktrees changed a file, the age of the change decides, not of the branch: a branch with a
/// newer commit elsewhere may still carry the old copy. On a tie the first path wins, so answers are stable.
pub fn winners<'a>(
    trees: impl Iterator<Item = (&'a Path, &'a Known)>,
) -> HashMap<&'a Path, Vec<&'a str>> {
    let mut owner: HashMap<&str, (u64, &Path)> = HashMap::new();
    for (tree, known) in trees {
        // an edit that is not committed yet is newer than the commit
        let committed = known
            .committed
            .iter()
            .filter(|(f, _)| !known.edited.contains_key(*f));
        for (file, time) in committed.chain(&known.edited) {
            let best = owner.entry(file).or_insert((*time, tree));
            if *time > best.0 || *time == best.0 && tree < best.1 {
                *best = (*time, tree);
            }
        }
    }
    let mut out: HashMap<&Path, Vec<&str>> = HashMap::new();
    for (file, (_, tree)) in owner {
        out.entry(tree).or_default().push(file);
    }
    out
}

/// Brings `known` up to date. `on_disk`: the tree's files as (relative path, modification time in ns, size).
/// `None`: git failed, so nothing new is known.
pub fn update(
    repo: &Repo,
    main: &str,
    tree: &Worktree,
    on_disk: &[(String, i64, i64)],
    known: &Known,
) -> Option<Known> {
    let index = git_dirs(&tree.path)?.0.join("index");
    let index_time = index
        .metadata()
        .ok()?
        .modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?;
    let mut out = known.clone();
    let differs = |file: &str| {
        std::fs::read(tree.path.join(file))
            .is_ok_and(|content| std::fs::read(repo.path.join(file)).ok() != Some(content))
    };
    let run = |args: &[&str], paths: &[&str]| {
        let args: Vec<&str> = args
            .iter()
            .copied()
            .chain(["--"])
            .chain(paths.iter().copied())
            .collect();
        git(&tree.path, &args)
    };
    let dirs: Vec<&str> = repo.dirs.iter().map(String::as_str).collect();

    let key = format!("2 {main} {} {}", tree.head, index_time.as_nanos());
    if key != known.committed_key {
        let base = git(&tree.path, &["merge-base", main, &tree.head])?;
        let base = base.trim();
        // --cached compares with the git index and does not look at the files, so it is fast
        let changed = run(&["diff", "--cached", "--name-only", base], &dirs)?;
        let mut files: HashMap<String, u64> = changed.lines().map(|f| (f.to_string(), 0)).collect();
        let mut time = 0;
        for line in run(
            &[
                "log",
                "--format=@%ct",
                "--name-only",
                &format!("{base}..{}", tree.head),
            ],
            &dirs,
        )?
        .lines()
        {
            if let Some(t) = line.strip_prefix('@').and_then(|t| t.parse().ok()) {
                time = t;
            } else if let Some(t) = files.get_mut(line) {
                *t = time.max(*t);
            }
        }
        out.deleted = files
            .iter()
            .filter(|(f, _)| !tree.path.join(f).exists() && repo.path.join(f).is_file())
            .map(|(f, t)| (f.clone(), *t))
            .collect();
        files.retain(|f, _| differs(f));
        (out.committed_key, out.committed) = (key, files);
    }

    // Edited or new files: whatever does not match the size and time git noted at checkout.
    let noted = read_index(&std::fs::read(index).ok()?)?;
    let suspects: Vec<&(String, i64, i64)> = on_disk
        .iter()
        .filter(|(path, mtime, size)| {
            noted.get(path.as_bytes()).is_none_or(|n| {
                n.size != *size as u32
                    || i64::from(n.secs) != mtime / 1_000_000_000
                    || n.nanos != 0 && i64::from(n.nanos) != mtime % 1_000_000_000
            })
        })
        .collect();
    let key = suspects
        .iter()
        .fold(String::new(), |k, (p, t, s)| k + &format!("{p} {t} {s}\n"))
        + main;
    if key != known.edited_key {
        out.edited.clear();
        // A checkout can touch a file without changing it; git compares the content and knows what is ignored.
        for part in suspects.chunks(200) {
            let paths: Vec<&str> = part.iter().map(|x| x.0.as_str()).collect();
            let changed = run(&["diff", "--name-only"], &paths)?
                + &run(&["ls-files", "-o", "--exclude-standard"], &paths)?;
            let changed: HashSet<&str> = changed.lines().collect();
            let real = part
                .iter()
                .filter(|(p, ..)| changed.contains(p.as_str()) && differs(p));
            out.edited
                .extend(real.map(|(p, t, _)| (p.clone(), (t / 1_000_000_000) as u64)));
        }
        out.edited_key = key;
    }
    Some(out)
}

struct Noted {
    secs: u32,
    nanos: u32,
    size: u32,
}

/// Git's index file (versions 2 to 4): path -> size and time at the last checkout or `git add`.
fn read_index(bytes: &[u8]) -> Option<HashMap<Vec<u8>, Noted>> {
    let number = |at: usize| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    if bytes.get(..4)? != b"DIRC" {
        return None;
    }
    let (version, count) = (number(4)?, number(8)?);
    let mut out = HashMap::with_capacity(count as usize);
    let mut at = 12;
    let mut path: Vec<u8> = vec![];
    for _ in 0..count {
        let noted = Noted {
            secs: number(at + 8)?,
            nanos: number(at + 12)?,
            size: number(at + 36)?,
        };
        let extended = version >= 3 && bytes.get(at + 60)? & 0x40 != 0;
        let mut p = at + 62 + if extended { 2 } else { 0 };
        if version == 4 {
            // the path is stored as: how many bytes to drop from the previous one, then the new ending
            let mut byte = *bytes.get(p)?;
            let mut drop = usize::from(byte & 0x7f);
            p += 1;
            while byte & 0x80 != 0 {
                byte = *bytes.get(p)?;
                drop = ((drop + 1) << 7) | usize::from(byte & 0x7f);
                p += 1;
            }
            path.truncate(path.len().checked_sub(drop)?);
        } else {
            path.clear();
        }
        let len = bytes.get(p..)?.iter().position(|b| *b == 0)?;
        path.extend_from_slice(&bytes[p..p + len]);
        at = if version == 4 {
            p + len + 1
        } else {
            at + ((p + len - at) / 8 + 1) * 8
        };
        out.insert(path.clone(), noted);
    }
    Some(out)
}
