//! Commit messages say in plain words why a file changed, often in words the code itself never uses.
//! Each message becomes a searchable section of the files it touched.
use crate::branches::{self, Worktree};
use crate::config::Repo;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashSet;

pub const SCHEMA: &str = "
CREATE TABLE history(path TEXT NOT NULL, time INTEGER NOT NULL, message TEXT NOT NULL, files INTEGER NOT NULL);
CREATE INDEX history_path ON history(path, time);
CREATE INDEX history_time ON history(time);
CREATE TABLE history_heads(repo TEXT PRIMARY KEY, heads TEXT NOT NULL);
";
/// A commit that touches more files than this says little about each of them.
const MAX_FILES: usize = 12;
/// Newest messages used per file.
const PER_FILE: usize = 60;

pub struct Message {
    pub text: String,
    pub files: usize,
}

struct Commit {
    time: i64,
    message: String,
    files: Vec<String>,
}

fn read(repo: &Repo, heads: &[&str], known: &[&str]) -> Option<Vec<Commit>> {
    // For measuring only: hides the commits the questions were made from.
    let before = std::env::var("DUBSAR_HISTORY_BEFORE")
        .ok()
        .map(|t| format!("--before=@{t}"));
    let mut args = vec!["log", "--no-merges", "--name-only", "--format=%x01%ct %s"];
    args.extend(before.as_deref());
    args.extend(heads);
    if !known.is_empty() {
        args.push("--not");
        args.extend(known);
    }
    args.push("--");
    args.extend(repo.dirs.iter().map(String::as_str));
    let log = branches::git(&repo.path, &args)?;
    let commit = |c: &str| {
        let (head, files) = c.split_once('\n').unwrap_or((c, ""));
        let (time, message) = head.split_once(' ')?;
        let files = files
            .lines()
            .filter(|f| !f.is_empty())
            .map(String::from)
            .collect();
        Some(Commit {
            time: time.parse().ok()?,
            message: message.chars().take(300).collect(),
            files,
        })
    };
    Some(log.split('\u{1}').skip(1).filter_map(commit).collect())
}

pub struct News {
    repo: String,
    heads: String,
    commits: Vec<Commit>,
    from_scratch: bool,
}

/// Commits not read yet; `None` if there are none (the usual case, decided without running git).
pub fn news(db: &Connection, repo: &Repo, main: &str, trees: &[Worktree]) -> Result<Option<News>> {
    let mut heads: Vec<&str> = std::iter::once(main)
        .chain(trees.iter().map(|t| t.head.as_str()))
        .collect();
    heads.sort_unstable();
    heads.dedup();
    let joined = heads.join(" ");
    let known: Option<String> = db
        .query_row(
            "SELECT heads FROM history_heads WHERE repo=?1",
            [&repo.name],
            |r| r.get(0),
        )
        .optional()?;
    if known.as_deref() == Some(&joined) {
        return Ok(None);
    }
    let since: Vec<&str> = known
        .as_deref()
        .map(|k| k.split(' ').collect())
        .unwrap_or_default();
    // An old head may be gone after a rebase; then everything is read again.
    let (commits, from_scratch) = match read(repo, &heads, &since) {
        Some(c) => (c, since.is_empty()),
        None => match read(repo, &heads, &[]) {
            Some(c) => (c, true),
            None => return Ok(None),
        },
    };
    Ok(Some(News {
        repo: repo.name.clone(),
        heads: joined,
        commits,
        from_scratch,
    }))
}

/// Stores new messages and marks the files they touch to be indexed again.
pub fn store(tx: &Connection, news: &News) -> Result<()> {
    if news.from_scratch {
        let prefix = format!("{}/", news.repo);
        tx.execute(
            "DELETE FROM history WHERE substr(path,1,length(?1))=?1",
            [&prefix],
        )?;
    }
    let mut touched = HashSet::new();
    for c in news.commits.iter().filter(|c| c.files.len() <= MAX_FILES) {
        for f in &c.files {
            let path = format!("{}/{f}", news.repo);
            tx.prepare_cached("INSERT INTO history VALUES(?1,?2,?3,?4)")?
                .execute(params![path, c.time, c.message, c.files.len() as i64])?;
            touched.insert(path);
        }
    }
    for path in touched {
        tx.prepare_cached("UPDATE file SET mtime=0 WHERE main_path=?1")?
            .execute([path])?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO history_heads VALUES(?1,?2)",
        [&news.repo, &news.heads],
    )?;
    Ok(())
}

pub fn messages(tx: &Connection, main_path: &str) -> Result<Vec<Message>> {
    let mut q = tx.prepare_cached(
        "SELECT DISTINCT message,files FROM history WHERE path=?1 ORDER BY time DESC LIMIT ?2",
    )?;
    let rows = q.query_map(params![main_path, PER_FILE as i64], |r| {
        Ok(Message {
            text: r.get(0)?,
            files: r.get::<_, i64>(1)? as usize,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}
