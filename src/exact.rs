//! Exact references. A language analyzer writes a SCIP file (https://github.com/sourcegraph/scip), which is
//! imported into the index; afterwards the analyzer does not have to run. Files changed since the analysis
//! are never reported as exact: for those the caller falls back to matching by name.
use crate::config::Config;
use crate::targets::Target;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, TransactionBehavior, params};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SCHEMA: &str = "
CREATE TABLE analysis(name TEXT PRIMARY KEY, time INTEGER NOT NULL, first INTEGER NOT NULL, last INTEGER NOT NULL,
  seen TEXT NOT NULL);
CREATE TABLE exact_file(path TEXT NOT NULL, analysis TEXT NOT NULL, mtime INTEGER NOT NULL, size INTEGER NOT NULL, PRIMARY KEY(path, analysis)) WITHOUT ROWID;
CREATE TABLE exact_symbol(id INTEGER PRIMARY KEY, name TEXT NOT NULL, full_name TEXT NOT NULL, kind TEXT NOT NULL, path TEXT, line INTEGER);
CREATE INDEX exact_symbol_name ON exact_symbol(name);
CREATE TABLE exact_use(symbol INTEGER NOT NULL, path TEXT NOT NULL, lines TEXT NOT NULL, PRIMARY KEY(symbol, path)) WITHOUT ROWID;
";

// ---------- SCIP: the few protobuf fields we need ----------

pub enum Value<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

pub struct Fields<'a>(pub &'a [u8]);

impl<'a> Fields<'a> {
    pub fn varint(&mut self) -> Option<u64> {
        let mut value = 0;
        for shift in (0..64).step_by(7) {
            let (first, rest) = self.0.split_first()?;
            self.0 = rest;
            value |= u64::from(first & 0x7f) << shift;
            if first & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }
}

impl<'a> Iterator for Fields<'a> {
    type Item = (u64, Value<'a>);
    fn next(&mut self) -> Option<Self::Item> {
        let key = self.varint()?;
        let value = match key & 7 {
            0 => Value::Number(self.varint()?),
            1 => Value::Bytes(self.take(8)?),
            2 => {
                let n = self.varint()?;
                Value::Bytes(self.take(usize::try_from(n).ok()?)?)
            }
            5 => Value::Bytes(self.take(4)?),
            _ => return None,
        };
        Some((key >> 3, value))
    }
}

#[derive(Default)]
struct Symbol {
    definition: Option<(String, u32)>,
    uses: BTreeMap<String, BTreeSet<u32>>,
}

/// SCIP bytes -> (analyzed files, symbols). Only files `shown` accepts are kept.
fn read_scip(
    bytes: &[u8],
    shown: impl Fn(&str) -> Option<String>,
) -> (Vec<String>, HashMap<&str, Symbol>) {
    let mut files = vec![];
    let mut symbols: HashMap<&str, Symbol> = HashMap::new();
    for (field, value) in Fields(bytes) {
        let (2, Value::Bytes(document)) = (field, value) else {
            continue;
        };
        let path = Fields(document).find_map(|(f, v)| match v {
            Value::Bytes(b) if f == 1 => std::str::from_utf8(b).ok(),
            _ => None,
        });
        let Some(path) = path.and_then(|p| shown(&p.replace('\\', "/"))) else {
            continue;
        };
        for (field, value) in Fields(document) {
            let (2, Value::Bytes(occurrence)) = (field, value) else {
                continue;
            };
            let (mut line, mut symbol, mut roles) = (None, "", 0);
            for (field, value) in Fields(occurrence) {
                match (field, value) {
                    (1, Value::Bytes(range)) => line = Fields(range).varint(),
                    (2, Value::Bytes(s)) => symbol = std::str::from_utf8(s).unwrap_or(""),
                    (3, Value::Number(r)) => roles = r,
                    _ => {}
                }
            }
            let Some(line) = line.map(|l| l as u32 + 1) else {
                continue;
            };
            if symbol.is_empty() || symbol.starts_with("local ") {
                continue;
            }
            let s = symbols.entry(symbol).or_default();
            if roles & 1 == 1 {
                s.definition.get_or_insert((path.clone(), line));
            } else {
                s.uses.entry(path.clone()).or_default().insert(line);
            }
        }
        files.push(path);
    }
    (files, symbols)
}

/// `rust-analyzer cargo game 0.1.0 world/impl#[Table]handle().` -> (handle, game::world::Table::handle, function)
pub fn readable(symbol: &str) -> Option<(String, String, &'static str)> {
    let mut head = symbol.splitn(5, ' ');
    let (package, descriptors) = (head.nth(2)?, head.nth(1)?);
    let mut parts: Vec<String> = vec![package.to_string()];
    let mut kind = "";
    let mut chars = descriptors.chars().peekable();
    let mut word = String::new();
    while let Some(c) = chars.next() {
        match c {
            '`' => word.extend(chars.by_ref().take_while(|c| *c != '`')),
            '[' => {
                // rust-analyzer writes `impl#[Type][Trait]`: the type names the scope, the trait is dropped
                let inside: String = chars
                    .by_ref()
                    .take_while(|c| *c != ']')
                    .filter(|c| *c != '`')
                    .collect();
                if parts.last().is_some_and(|p| p == "impl") {
                    parts.pop();
                    parts.push(inside.split('<').next().unwrap_or("").to_string());
                }
            }
            '(' => {
                // `name(+1).` is a method, `(name)` a parameter
                for c in chars.by_ref() {
                    if c == ')' {
                        break;
                    }
                }
                if chars.next_if_eq(&'.').is_some() {
                    parts.push(std::mem::take(&mut word));
                    kind = "function";
                }
            }
            '/' | '#' | '.' | '!' | ':' => {
                kind = match c {
                    '/' => "module",
                    '#' => "type",
                    '.' => "value",
                    '!' => "macro",
                    _ => "meta",
                };
                parts.push(std::mem::take(&mut word));
            }
            _ => word.push(c),
        }
    }
    let name = parts.last()?.clone();
    (parts.len() > 1 && !name.is_empty()).then(|| (name, parts.join("::"), kind))
}

// ---------- running and importing ----------

pub struct Analyzed {
    pub name: String,
    pub files: usize,
    pub symbols: usize,
    pub seconds: u64,
}

fn extension(path: &str) -> Option<&str> {
    path.rsplit_once('.').map(|x| x.1)
}

/// `files`: (path, modification time, size) of everything indexed. Only kinds of files the analyzer covers count:
/// a changed script does not call for a new run.
fn hash_files<'a>(
    files: impl Iterator<Item = (&'a str, i64, i64)>,
    name: &str,
    covered: &HashSet<&str>,
) -> String {
    use std::hash::{Hash, Hasher};
    let mut rows: Vec<_> = files
        .filter(|(path, ..)| {
            path.strip_prefix(name).is_some_and(|r| r.starts_with('/'))
                && extension(path).is_some_and(|e| covered.contains(e))
        })
        .collect();
    rows.sort_unstable();
    let mut hash = std::hash::DefaultHasher::new();
    rows.hash(&mut hash);
    format!("{:x}", hash.finish())
}

type Files = HashMap<String, (i64, i64)>;

fn indexed(db: &Connection) -> Result<Files> {
    Ok(db
        .prepare_cached("SELECT path,mtime,size FROM file")?
        .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
        .collect::<Result<_, _>>()?)
}

/// Changes when any file the analyzer reads changes, appears or disappears.
pub fn fingerprint(db: &Connection, name: &str) -> Result<String> {
    let covered: Vec<String> = db
        .prepare("SELECT path FROM exact_file WHERE analysis=?1")?
        .query_map([name], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let covered = covered.iter().filter_map(|p| extension(p)).collect();
    let files = indexed(db)?;
    let files = files.iter().map(|(p, (t, s))| (p.as_str(), *t, *s));
    Ok(hash_files(files, name, &covered))
}

/// Runs the configured analyzer and replaces what is known from its previous run.
/// The index stays usable meanwhile; the write itself takes seconds.
pub fn analyze(config: &Config, db: &mut Connection, t: &Target) -> Result<Analyzed> {
    let started = Instant::now();
    // Taken before the analyzer reads anything: a file edited during the run will not match and is not exact.
    let before = indexed(db)?;
    let out = config
        .database
        .with_extension(format!("{}.scip", std::process::id()));
    let result = run_analyzer(t, &out, false).and_then(|()| {
        std::fs::read(&out)
            .with_context(|| format!("no output from the analyzer: {}", out.display()))
    });
    let _ = std::fs::remove_file(&out);
    let bytes = result?;
    let (files, symbols) = read_scip(&bytes, |p| {
        let path = format!("{}/{p}", t.name);
        if before.contains_key(&path) {
            return Some(path);
        }
        // Not changed in this worktree: the file is indexed as part of the main tree.
        let (main_name, main_path) = t.main.as_ref()?;
        let path = format!("{main_name}/{p}");
        let same = before.contains_key(&path)
            && std::fs::read(t.path.join(p)).ok()? == std::fs::read(main_path.join(p)).ok()?;
        same.then_some(path)
    });
    if files.is_empty() {
        bail!(
            "the analyzer covered none of the indexed files under {}; check `path` and `name`",
            t.name
        );
    }
    // From the same list: what changed during the run makes another one due.
    let seen = hash_files(
        before.iter().map(|(p, (t, s))| (p.as_str(), *t, *s)),
        &t.name,
        &files.iter().filter_map(|p| extension(p)).collect(),
    );
    // Written in small steps, so that nobody who has changed files to index waits for long. Ids outside every
    // analysis mean nothing to a reader; the last step makes the new ones count, all at once.
    remove_leftovers(db)?;
    let first: i64 = db.query_row(
        "SELECT max((SELECT coalesce(max(last),0) FROM analysis),(SELECT coalesce(max(id),0) FROM exact_symbol))+1",
        [],
        |r| r.get(0),
    )?;
    let mut id = first;
    let readable: Vec<_> = symbols
        .iter()
        .filter_map(|(symbol, s)| Some((readable(symbol)?, s)))
        .collect();
    for part in readable.chunks(STEP) {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for ((name, full_name, kind), s) in part {
            let (path, line) = s.definition.clone().unzip();
            tx.prepare_cached("INSERT INTO exact_symbol VALUES(?1,?2,?3,?4,?5,?6)")?
                .execute(params![id, name, full_name, kind, path, line])?;
            for (path, lines) in &s.uses {
                let lines = lines
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                tx.prepare_cached("INSERT INTO exact_use VALUES(?1,?2,?3)")?
                    .execute(params![id, path, lines])?;
            }
            id += 1;
        }
        tx.commit()?;
        let_others_write();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute("DELETE FROM exact_file WHERE analysis=?1", [&t.name])?;
    for path in &files {
        let (mtime, size) = before[path];
        tx.prepare_cached("INSERT OR REPLACE INTO exact_file VALUES(?1,?2,?3,?4)")?
            .execute(params![path, t.name, mtime, size])?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO analysis VALUES(?1,?2,?3,?4,?5)",
        params![t.name, now, first, id - 1, seen],
    )?;
    tx.commit()?;
    remove_leftovers(db)?;
    Ok(Analyzed {
        name: t.name.clone(),
        files: files.len(),
        symbols: (id - first) as usize,
        seconds: started.elapsed().as_secs(),
    })
}

/// Symbols written or deleted in one go; takes milliseconds.
const STEP: usize = 1000;

/// SQLite does not queue writers: without a pause the others would only get a turn by luck.
fn let_others_write() {
    std::thread::sleep(Duration::from_millis(10));
}

/// Deletes what belongs to no analysis: replaced results, and those of a run that was stopped half way.
/// Only called while holding the analysis lock.
fn remove_leftovers(db: &mut Connection) -> Result<()> {
    let mut known: Vec<(i64, i64)> = db
        .prepare("SELECT first,last FROM analysis ORDER BY first")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    known.push((i64::MAX, i64::MAX));
    let mut from = 0;
    for (first, last) in known {
        loop {
            // the end of the next step inside this gap
            let to: Option<i64> = db.query_row(
                "SELECT max(id) FROM (SELECT id FROM exact_symbol WHERE id>=?1 AND id<?2 ORDER BY id LIMIT ?3)",
                params![from, first, STEP as i64],
                |r| r.get(0),
            )?;
            let Some(to) = to else { break };
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "DELETE FROM exact_use WHERE symbol BETWEEN ?1 AND ?2",
                [from, to],
            )?;
            tx.execute(
                "DELETE FROM exact_symbol WHERE id BETWEEN ?1 AND ?2",
                [from, to],
            )?;
            tx.commit()?;
            let_others_write();
        }
        from = last.saturating_add(1);
    }
    Ok(())
}

pub fn names(db: &Connection) -> Result<Vec<String>> {
    Ok(db
        .prepare("SELECT name FROM analysis")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

/// Drops what an analysis found, e.g. of a worktree that was merged. The next analysis frees the space.
pub fn forget(db: &Connection, name: &str) -> Result<()> {
    db.execute("DELETE FROM analysis WHERE name=?1", [name])?;
    db.execute("DELETE FROM exact_file WHERE analysis=?1", [name])?;
    Ok(())
}

/// `waiting`: somebody waits for the answer. Otherwise it only gets the time nobody else wants, which on a busy
/// machine can be none at all.
pub fn run_analyzer(t: &Target, out: &std::path::Path, waiting: bool) -> Result<()> {
    let fill = |s: &String| {
        s.replace("{path}", &t.path.to_string_lossy())
            .replace("{out}", &out.to_string_lossy())
    };
    let (program, args) = t
        .settings
        .command
        .split_first()
        .context("empty analyzer command")?;
    let mut cmd = if waiting || cfg!(windows) {
        Command::new(program)
    } else {
        let mut nice = Command::new("nice");
        nice.args(["-n", "19", program]);
        nice
    };
    cmd.args(args.iter().map(fill))
        .envs(&t.settings.env)
        .current_dir(&t.path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        &mut cmd,
        0x0800_0000 | if waiting { 0x20 } else { 0x40 }, // no window; normal priority, or idle like `nice`
    );
    let done = cmd
        .output()
        .with_context(|| format!("cannot start the analyzer `{program}`"))?;
    if !done.status.success() {
        let log = String::from_utf8_lossy(&done.stderr);
        let tail: Vec<&str> = log.lines().rev().take(5).collect();
        bail!(
            "the analyzer failed for {}: {}",
            t.name,
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        );
    }
    Ok(())
}

// ---------- asking ----------

/// One thing with the asked name, as the analyzer sees it.
pub struct Exact {
    pub full_name: String,
    pub kind: String,
    /// `None`: defined outside the indexed files (a library).
    pub definition: Option<(String, i64)>,
    /// The defining file has changed since the analysis, so this may no longer hold.
    pub outdated: bool,
    pub uses: Vec<(String, String)>,
}

/// Which files each analysis still describes: unchanged since, and not replaced by a newer copy in a worktree.
pub struct Current {
    /// (first symbol id, last symbol id, files)
    analyses: Vec<(i64, i64, HashSet<String>)>,
}

impl Current {
    pub fn load(db: &Connection) -> Result<Current> {
        let mut files: HashMap<String, HashSet<String>> = HashMap::new();
        let mut q = db.prepare(
            "SELECT e.analysis,e.path FROM exact_file e JOIN file f ON f.path=e.path AND f.mtime=e.mtime AND f.size=e.size
             WHERE f.in_worktree=1 OR f.main_path NOT IN (SELECT main_path FROM file WHERE in_worktree=1)",
        )?;
        for row in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))? {
            let (analysis, path) = row?;
            files.entry(analysis).or_default().insert(path);
        }
        let mut q = db.prepare("SELECT first,last,name FROM analysis")?;
        let rows = q.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                files.remove(&r.get::<_, String>(2)?).unwrap_or_default(),
            ))
        })?;
        Ok(Current {
            analyses: rows.collect::<Result<_, _>>()?,
        })
    }

    /// Does any analysis describe this file as it is now?
    pub fn covers(&self, path: &str) -> bool {
        self.analyses.iter().any(|a| a.2.contains(path))
    }

    /// Does the analysis this symbol came from?
    fn holds(&self, symbol: i64, path: &str) -> bool {
        self.analyses
            .iter()
            .any(|a| (a.0..=a.1).contains(&symbol) && a.2.contains(path))
    }

    pub fn len(&self) -> usize {
        self.analyses
            .iter()
            .flat_map(|a| &a.2)
            .collect::<HashSet<_>>()
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// `name` may be qualified: `Table::handle`. Most used first; library items last.
pub fn find(db: &Connection, name: &str, current: &Current) -> Result<Vec<Exact>> {
    let last = name.rsplit("::").next().unwrap_or(name);
    // The same crate may be part of several analyses: of other projects, or of a worktree.
    let mut merged: BTreeMap<String, Exact> = BTreeMap::new();
    let mut lines: BTreeMap<(String, String), BTreeSet<u32>> = BTreeMap::new(); // (full name, path)
    let mut q = db.prepare("SELECT id,full_name,kind,path,line FROM exact_symbol WHERE name=?1")?;
    let mut uses = db.prepare("SELECT path,lines FROM exact_use WHERE symbol=?1")?;
    let rows = q.query_map([last], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<i64>>(4)?,
        ))
    })?;
    for row in rows {
        let (id, full_name, kind, path, line) = row?;
        if full_name != name && !full_name.ends_with(&format!("::{name}")) {
            continue;
        }
        for u in uses.query_map([id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })? {
            let (path, at) = u?;
            if current.holds(id, &path) {
                lines
                    .entry((full_name.clone(), path))
                    .or_default()
                    .extend(at.split(',').filter_map(|l| l.parse::<u32>().ok()));
            }
        }
        let e = merged.entry(full_name.clone()).or_insert(Exact {
            full_name,
            kind,
            definition: None,
            outdated: false,
            uses: vec![],
        });
        if let Some(definition) = path.zip(line) {
            let holds = current.holds(id, &definition.0);
            if holds || e.definition.is_none() {
                e.outdated = !holds;
                e.definition = Some(definition);
            }
        }
    }
    for ((full, path), lines) in lines {
        let lines = lines
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        merged
            .entry(full)
            .and_modify(|e| e.uses.push((path, lines)));
    }
    let mut out: Vec<Exact> = merged
        .into_values()
        .filter(|e| !e.uses.is_empty() || e.definition.is_some() && !e.outdated)
        .collect();
    out.sort_by_key(|e| (e.definition.is_none(), std::cmp::Reverse(e.uses.len())));
    Ok(out)
}

/// Everything a file defines, with its uses.
pub fn defined_in(db: &Connection, path: &str, current: &Current) -> Result<Vec<Exact>> {
    let names: Vec<String> = db
        .prepare("SELECT DISTINCT full_name FROM exact_symbol WHERE path=?1")?
        .query_map([path], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut out = vec![];
    for name in names {
        out.extend(
            find(db, &name, current)?.into_iter().filter(|e| {
                e.full_name == name && e.definition.as_ref().is_some_and(|d| d.0 == path)
            }),
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbols_become_readable() {
        let r = |s: &str| readable(&format!("rust-analyzer cargo game 0.1.0 {s}")).unwrap();
        assert_eq!(
            r("world/build()."),
            ("build".into(), "game::world::build".into(), "function")
        );
        assert_eq!(
            r("world/impl#[Table]handle()."),
            (
                "handle".into(),
                "game::world::Table::handle".into(),
                "function"
            )
        );
        assert_eq!(
            r("world/impl#[`Grid<T>`][`Iterator`]next()."),
            ("next".into(), "game::world::Grid::next".into(), "function")
        );
        assert_eq!(
            r("world/Kind#Stone#"),
            ("Stone".into(), "game::world::Kind::Stone".into(), "type")
        );
        assert_eq!(
            r("world/Table#size."),
            ("size".into(), "game::world::Table::size".into(), "value")
        );
        assert_eq!(r("put!"), ("put".into(), "game::put".into(), "macro"));
    }

    #[test]
    fn broken_scip_does_not_panic() {
        for bytes in [
            &b""[..],
            b"\x12",
            b"\x12\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff",
            b"\x12\x05\x0a\x03abc",
            b"\x12\x02\x12\x01",
        ] {
            read_scip(bytes, |p| Some(p.to_string()));
        }
    }
}
