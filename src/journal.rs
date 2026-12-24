//! What cannot be rebuilt from the files: who is working on what, what was tried and did not work, and which
//! checks ran on which version of the code. It lives in its own database, which is only ever migrated forward.
use crate::config::Config;
use crate::{branches, show};
use anyhow::{Result, bail};
use rusqlite::{Connection, params};
use std::collections::HashSet;
use std::fmt::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Each step brings the database one version further. Never edit a step that has been released; add one.
const STEPS: &[&str] = &["
CREATE TABLE note(id INTEGER PRIMARY KEY, kind TEXT NOT NULL, agent TEXT NOT NULL, text TEXT NOT NULL, tree TEXT NOT NULL,
  time INTEGER NOT NULL, expires INTEGER NOT NULL, closed INTEGER);
CREATE TABLE note_path(note INTEGER NOT NULL, path TEXT NOT NULL, PRIMARY KEY(note, path)) WITHOUT ROWID;
CREATE INDEX note_path_path ON note_path(path);
CREATE TABLE proof(id INTEGER PRIMARY KEY, agent TEXT NOT NULL, label TEXT NOT NULL, command TEXT NOT NULL, tree TEXT NOT NULL,
  scope TEXT NOT NULL, head TEXT NOT NULL, dirty TEXT NOT NULL, exit_code INTEGER, seconds INTEGER NOT NULL, time INTEGER NOT NULL,
  disturbed INTEGER NOT NULL, result TEXT NOT NULL);
", "
CREATE TABLE meaning(word TEXT NOT NULL, other TEXT NOT NULL, agent TEXT NOT NULL, time INTEGER NOT NULL, said INTEGER NOT NULL,
  PRIMARY KEY(word, other)) WITHOUT ROWID;
CREATE TABLE path(words TEXT NOT NULL, path TEXT NOT NULL, agent TEXT NOT NULL, time INTEGER NOT NULL, walks INTEGER NOT NULL,
  PRIMARY KEY(words, path)) WITHOUT ROWID;
"];
const DOING_HOURS: u64 = 4;
/// Agents forget to say that they are done. A claim whose files nobody has changed for this long warns no one.
const QUIET_MINUTES: i64 = 30;
/// A dead end older than this has probably been overtaken by other changes.
const TRIED_DAYS: u64 = 30;

pub fn open(config: &Config) -> Result<Connection> {
    let path = config
        .journal
        .clone()
        .unwrap_or_else(|| config.database.with_extension("journal.db"));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut db = crate::index::connect(&path)?;
    db.execute_batch("PRAGMA synchronous=FULL")?;
    let version = |db: &Connection| {
        db.query_row("PRAGMA user_version", [], |r| {
            r.get::<_, i64>(0).map(|v| v as usize)
        })
    };
    if version(&db)? < STEPS.len() {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for step in &STEPS[version(&tx)?.min(STEPS.len())..] {
            tx.execute_batch(step)?;
        }
        tx.pragma_update(None, "user_version", STEPS.len() as i64)?;
        tx.commit()?;
    }
    if version(&db)? > STEPS.len() {
        bail!(
            "the journal was written by a newer version of dubsar; use that one (nothing was changed)"
        );
    }
    Ok(db)
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn age(time: i64) -> String {
    match (now() - time).max(0) {
        s if s < 90 => "just now".to_string(),
        s if s < 5400 => format!("{} min ago", (s + 30) / 60),
        s if s < 129_600 => format!("{} h ago", (s + 1800) / 3600),
        s => format!("{} days ago", (s + 43_200) / 86_400),
    }
}

fn slashes(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// `path` as it is called in the main tree, so that notes made in different worktrees meet.
/// Unknown files and directories are fine: an agent may announce a file it is about to create.
fn main_path(config: &Config, db: &Connection, dir: &str, path: &str) -> Result<String> {
    if let [(shown, _)] = &show::files(db, path)?[..] {
        return Ok(
            db.query_row("SELECT main_path FROM file WHERE path=?1", [shown], |r| {
                r.get(0)
            })?,
        );
    }
    let full = slashes(&Path::new(dir).join(path));
    let inside = |root: &Path| {
        let root = slashes(root);
        let head = full.get(..root.len())?;
        (head.eq_ignore_ascii_case(&root)).then(|| full[root.len()..].trim_matches('/').to_string())
    };
    for repo in &config.repo {
        let trees = branches::active(repo).1;
        for tree in trees
            .iter()
            .map(|t| t.path.as_path())
            .chain([repo.path.as_path()])
        {
            if let Some(rest) = inside(tree) {
                return Ok(format!("{}/{rest}", repo.name)
                    .trim_matches('/')
                    .to_string());
            }
            let shown = trees
                .iter()
                .find(|t| t.path == tree)
                .map(|t| branches::shown_name(repo, t));
            if let Some(rest) =
                shown.and_then(|s| path.strip_prefix(&format!("{s}/")).map(String::from))
            {
                return Ok(format!("{}/{rest}", repo.name));
            }
        }
    }
    for root in &config.root {
        if let Some(rest) = inside(&root.path) {
            return Ok(format!("{}/{rest}", root.name)
                .trim_matches('/')
                .to_string());
        }
    }
    Ok(path.replace('\\', "/").trim_matches('/').to_string())
}

/// The worktree `dir` is in; empty for the main tree and anything else.
fn worktree(config: &Config, dir: &str) -> String {
    let dir = dir.replace('\\', "/").to_lowercase();
    config
        .repo
        .iter()
        .flat_map(|r| branches::active(r).1)
        .map(|t| slashes(&t.path))
        .find(|t| {
            dir.strip_prefix(&t.to_lowercase())
                .is_some_and(|r| r.is_empty() || r.starts_with('/'))
        })
        .unwrap_or_default()
}

struct Note {
    id: i64,
    kind: String,
    agent: String,
    text: String,
    time: i64,
    paths: Vec<String>,
    /// The note itself or the last change to one of its files, in any worktree.
    moved: i64,
}

impl Note {
    fn is_quiet(&self) -> bool {
        self.kind == "doing" && now() - self.moved > QUIET_MINUTES * 60
    }

    fn print(&self, out: &mut String) -> Result<()> {
        let what = if self.is_quiet() {
            "said this but its files have not changed for a while, probably over"
        } else if self.kind == "doing" {
            "is working on this"
        } else {
            "tried without success"
        };
        writeln!(
            out,
            "NOTE from agent \"{}\", {}, {what}: {}",
            self.agent,
            age(self.time),
            self.text
        )?;
        Ok(())
    }
}

/// Notes that still count: not closed, not expired, and their worktree still exists.
fn open_notes(journal: &Connection, db: &Connection) -> Result<Vec<Note>> {
    let mut changed = db.prepare_cached(
        "SELECT coalesce(max(mtime),0)/1000000000 FROM file WHERE main_path=?1 OR main_path>=?1||'/' AND main_path<?1||'0'",
    )?;
    let mut q = journal.prepare_cached(
        "SELECT id,kind,agent,text,time,tree FROM note WHERE closed IS NULL AND expires>?1 ORDER BY kind,time DESC",
    )?;
    let mut paths = journal.prepare_cached("SELECT path FROM note_path WHERE note=?1")?;
    let rows = q.query_map([now()], |r| {
        let note = Note {
            id: r.get(0)?,
            kind: r.get(1)?,
            agent: r.get(2)?,
            text: r.get(3)?,
            time: r.get(4)?,
            paths: vec![],
            moved: r.get(4)?,
        };
        Ok((note, r.get::<_, String>(5)?))
    })?;
    let mut out = vec![];
    for row in rows {
        let (mut note, tree) = row?;
        if note.kind == "doing" && !tree.is_empty() && !Path::new(&tree).is_dir() {
            continue;
        }
        note.paths = paths
            .query_map([note.id], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for p in &note.paths {
            note.moved = note.moved.max(changed.query_row([p], |r| r.get(0))?);
        }
        out.push(note);
    }
    Ok(out)
}

/// The same file, or one is a directory that contains the other.
fn touches(a: &str, b: &str) -> bool {
    let inside = |a: &str, b: &str| {
        a.strip_prefix(b)
            .is_some_and(|r| r.is_empty() || r.starts_with('/'))
    };
    inside(a, b) || inside(b, a)
}

/// What others wrote about these files (names of the main tree). Own claims are not repeated to their author.
pub fn about(
    journal: &Connection,
    db: &Connection,
    out: &mut String,
    paths: &HashSet<String>,
    agent: &str,
) -> Result<()> {
    let notes = open_notes(journal, db)?;
    let fits = notes.iter().filter(|n| {
        !n.is_quiet()
            && (n.kind != "doing" || n.agent != agent)
            && n.paths.iter().any(|p| paths.iter().any(|q| touches(q, p)))
    });
    for note in fits.take(4) {
        note.print(out)?;
    }
    Ok(())
}

pub struct New<'a> {
    pub kind: &'a str,
    pub agent: &'a str,
    pub text: &'a str,
    pub files: &'a [String],
    pub hours: Option<u64>,
    pub dir: &'a str,
}

/// Writes a note down and tells what others have on the same files.
pub fn add(
    config: &Config,
    db: &Connection,
    journal: &mut Connection,
    out: &mut String,
    new: &New,
) -> Result<()> {
    if new.agent.is_empty() {
        bail!("who are you? pass --as NAME or set DUBSAR_AGENT");
    }
    let mut paths = HashSet::new();
    for f in new.files {
        paths.insert(main_path(config, db, new.dir, f)?);
    }
    let hours = new.hours.unwrap_or(if new.kind == "doing" {
        DOING_HOURS
    } else {
        TRIED_DAYS * 24
    });
    let tx = journal.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    about(&tx, db, out, &paths, new.agent)?;
    if new.kind == "doing" {
        // An agent does one thing at a time; the new claim replaces its last one.
        close(&tx, new.agent)?;
    }
    tx.execute(
        "INSERT INTO note(kind,agent,text,tree,time,expires) VALUES(?1,?2,?3,?4,?5,?6)",
        params![
            new.kind,
            new.agent,
            new.text.split_whitespace().collect::<Vec<_>>().join(" "),
            worktree(config, new.dir),
            now(),
            now() + hours as i64 * 3600
        ],
    )?;
    let id = tx.last_insert_rowid();
    for p in &paths {
        tx.execute("INSERT INTO note_path VALUES(?1,?2)", params![id, p])?;
    }
    tx.commit()?;
    let mut paths: Vec<_> = paths.into_iter().collect();
    paths.sort();
    let about = if paths.is_empty() {
        " (no --file given, so nobody is warned)".to_string()
    } else {
        format!(" for {}", paths.join(", "))
    };
    writeln!(out, "noted{about}, for {hours} hours")?;
    Ok(())
}

/// Ends what this agent said it was doing.
pub fn close(journal: &Connection, agent: &str) -> Result<usize> {
    Ok(journal.execute(
        "UPDATE note SET closed=?2 WHERE kind='doing' AND agent=?1 AND closed IS NULL",
        params![agent, now()],
    )?)
}

/// Everything open, for programs.
pub fn open_list(journal: &Connection, db: &Connection) -> Result<Vec<serde_json::Value>> {
    let notes = open_notes(journal, db)?;
    Ok(notes
        .iter()
        .map(|n| {
            serde_json::json!({
                "kind": n.kind, "agent": n.agent, "text": n.text, "time": n.time, "paths": n.paths, "quiet": n.is_quiet(),
            })
        })
        .collect())
}

/// Everything open, or what mentions `word`.
pub fn list(
    journal: &Connection,
    db: &Connection,
    out: &mut String,
    word: &str,
    max: usize,
) -> Result<()> {
    let word = crate::text::fold(word.trim());
    let notes: Vec<Note> = open_notes(journal, db)?
        .into_iter()
        .filter(|n| {
            [&n.agent, &n.text]
                .into_iter()
                .chain(&n.paths)
                .any(|s| crate::text::fold(s).contains(&word))
        })
        .collect();
    for n in notes.iter().take(max) {
        n.print(out)?;
        if !n.paths.is_empty() {
            writeln!(out, "    {}", n.paths.join(", "))?;
        }
    }
    if notes.is_empty() {
        writeln!(out, "no notes")?;
    } else if notes.len() > max {
        writeln!(out, "({} more, use -n)", notes.len() - max)?;
    }
    Ok(())
}
